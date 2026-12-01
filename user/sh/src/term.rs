//! Interactive support: the line editor on the shell's streams, the `vibe_rt::tty` control
//! channel (window size, Ctrl-C), Tab completion, and waiting for foreground programs.
//!
//! The line editor runs in every interactive mode (it only echoes plain text unless the line
//! is edited, and typed-ahead input waits in `pending`, so scripted input is never lost).
//! Modes:
//! * **terminal** (a control channel came with the streams — the GUI terminal, the serial
//!   console's session): window size from WINSIZE, Ctrl-C as INTERRUPT notices, applied to
//!   the foreground programs by the rule of `vibe_rt::session`; colours and the window
//!   title unless `TERM=dumb`;
//! * otherwise (tests over channels): plain text only, 80 columns assumed, Ctrl-C as the
//!   `0x03` byte, foreground programs get an empty input.
//!
//! `-c` and scripts with a control channel still catch Ctrl-C and pass it on to their
//! programs (and stop), so an interrupt never leaves an orphan behind.
//!
//! **Type-ahead** (a tty's INTR): nothing typed before a Ctrl-C runs after it. At the prompt
//! the Ctrl-C drops the line being edited and the input queued but not read yet; while a
//! foreground job runs, a Ctrl-C that terminates it drops the input queued behind it too
//! (one that a program caught leaves the queue to that program). The terminal side drops
//! what it still holds ([`Shell::discard_type_ahead`] says where the two meet).

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::WaitItem;
use vibe_rt::abi::{limits, obj, signals};
use vibe_rt::env;
use vibe_rt::fs::{self, path};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::lineedit::{Complete, Editor, Event};
use vibe_rt::session::{Child, Interrupted};
use vibe_rt::tty::{Control, Notice, WinSize};

use crate::Shell;
use crate::shell::Mode;

pub struct Term {
    /// Control channel from the terminal (terminal mode).
    pub ctl: Option<Control>,
    pub editor: Editor,
    pub size: WinSize,
    /// Colours (and the window title) on.
    pub color: bool,
    scratch: Vec<u8>,
}

impl Term {
    /// `ctl`: the control channel the shell was started with.
    pub fn new(ctl: Option<Control>, mode: Mode) -> Term {
        let interactive = mode == Mode::Interactive;
        // A builtin running as a pipeline stage is a plain program: Ctrl-C ends it.
        if let Some(c) = ctl.as_ref().filter(|_| mode != Mode::Stage) {
            // Ctrl-C at the prompt cancels the line; while a program runs it goes to the
            // program. It must not kill the shell.
            let _ = c.send(Notice::CatchInterrupt(true));
        }
        let dumb = env::var("TERM").is_some_and(|t| t == "dumb");
        Term {
            color: ctl.is_some() && interactive && !dumb,
            ctl,
            editor: Editor::new(80),
            size: WinSize {
                cols: 80,
                rows: 24,
                width_px: 0,
                height_px: 0,
            },
            scratch: Vec::new(),
        }
    }

    pub fn cols(&self) -> usize {
        self.size.cols.max(2) as usize
    }
}

/// Completion of command names (builtins and `/bin`) and paths relative to the cwd.
struct Completer {
    cwd: String,
}

impl Complete for Completer {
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
        let real = path::resolve(&self.cwd, if dir.is_empty() { "." } else { dir });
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

    fn prompt(&self, cwd: &str) -> String {
        if self.term.color {
            alloc::format!("\x1b[1;32mvibe\x1b[0m:\x1b[1;34m{cwd}\x1b[0m$ ")
        } else {
            alloc::format!("vibe:{cwd}$ ")
        }
    }

    fn edit(&mut self, ed: &mut Editor) -> Option<String> {
        let mut buf = core::mem::take(&mut self.term.scratch);
        buf.clear();
        let cwd = env::current_dir();
        if self.term.color {
            // The window title, and zsh's trick for output that did not end its line: a
            // marker, then spaces up to the margin; at column 0 they end exactly there and
            // the prompt overwrites them, otherwise they wrap and the marker stays.
            buf.extend_from_slice(b"\x1b]0;sh: ");
            buf.extend_from_slice(cwd.as_bytes());
            buf.extend_from_slice(b"\x07\x1b[2;7m%\x1b[0m");
            buf.resize(buf.len() + self.term.cols() - 1, b' ');
            buf.extend_from_slice(b"\r\x1b[K");
        } else if self.out.last != b'\n' {
            buf.push(b'\n');
        }
        ed.set_cols(self.term.cols(), &mut buf);
        ed.start(&self.prompt(&cwd), &mut buf);
        let mut c = Completer { cwd };
        let result = loop {
            if !self.pending.is_empty() {
                // A Ctrl-C that came while a command ran discards the type-ahead read
                // with it: see the notices before running more of it.
                if self.term.ctl.is_some()
                    && let Some(i) = self.control()
                    && let Some(r) = self.at_prompt(i, ed, &mut buf)
                {
                    break r;
                }
                let (ev, used) = ed.feed_bytes(&self.pending, &mut buf, &mut c);
                self.pending.drain(..used);
                match ev {
                    Event::Pending => {}
                    Event::Line(l) => break Some(l),
                    // The byte 0x03 (no control channel): what follows it was typed after.
                    Event::Interrupt => break Some(String::new()),
                    Event::Eof => break None,
                }
            }
            let _ = self.out.write(&buf);
            buf.clear();
            let _ = self.out.flush();
            let i = self.wait_input();
            if let Some(r) = self.at_prompt(i, ed, &mut buf) {
                break r;
            }
        };
        let _ = self.out.write(&buf);
        self.term.scratch = buf;
        result
    }

    /// Applies `i` to the line being edited; `Some(result)` ends the line.
    fn at_prompt(
        &mut self,
        i: Input,
        ed: &mut Editor,
        buf: &mut Vec<u8>,
    ) -> Option<Option<String>> {
        match i {
            Input::Bytes => None,
            Input::Eof => Some(None),
            Input::Interrupt => {
                ed.interrupt(buf);
                self.discard_type_ahead();
                Some(Some(String::new()))
            }
            Input::Resized => {
                ed.set_cols(self.term.cols(), buf);
                None
            }
        }
    }

    /// Ctrl-C from the terminal discards type-ahead, as a tty's INTR does: the bytes the
    /// shell read but did not run, and those queued on its input. The notice and the bytes
    /// travel on two queues with no common order, so bytes typed *after* the Ctrl-C that are
    /// already queued when the shell sees it go too (a paste holding a Ctrl-C; never a
    /// person, whose next key comes long after the shell has handled it). Only a channel is
    /// drained (a file given as input is left alone), and boundedly.
    fn discard_type_ahead(&mut self) {
        self.pending.clear();
        if !self
            .input
            .handle()
            .info()
            .is_ok_and(|i| i.obj_type == obj::CHANNEL)
        {
            return;
        }
        let mut b = [0u8; 4096];
        let mut left = (limits::CHANNEL_QUEUE_MAX + 1) * limits::MSG_BYTES_MAX;
        while left > 0 {
            match self.input.try_read(&mut b) {
                Ok(k) if k > 0 => left = left.saturating_sub(k),
                // Empty, or the end of input (seen again by the next read).
                _ => break,
            }
        }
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
                Err(vibe_rt::Error::SHOULD_WAIT) => {}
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

    /// Reads the terminal's notices; returns what the shell must react to.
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
                    r = r.or(Some(Input::Resized));
                }
                Notice::Interrupt => r = Some(Input::Interrupt),
                Notice::CatchInterrupt(_) => {}
            }
        }
    }

    /// Waits until every started child has exited, filling `codes`. Ctrl-C is applied to
    /// each running child (delivered if it catches it, otherwise it is terminated); window
    /// sizes are forwarded; the terminal hanging up terminates them all.
    pub fn wait_children(&mut self, kids: &mut [Option<Child>], codes: &mut [Option<i64>]) {
        let _ = self.out.flush();
        // In plain interactive mode the programs have no input of their own: the shell
        // reads its input for 0x03. Scripts never read it (their programs do).
        let plain_ctrl_c = self.term.ctl.is_none() && self.mode == Mode::Interactive;
        let mut items: Vec<WaitItem> = Vec::with_capacity(2 * kids.len() + 1);
        loop {
            items.clear();
            for (k, c) in kids.iter_mut().zip(codes.iter_mut()) {
                let Some(k) = k else { continue };
                if c.is_some() {
                    continue;
                }
                if let Some(s) = k.try_status() {
                    *c = Some(s);
                    continue;
                }
                k.flush();
                items.push(wait_item(k.process(), signals::TERMINATED));
                if let Some(ctl) = k.control()
                    && !k.control_closed()
                {
                    items.push(wait_item(ctl, Control::SIGNALS));
                }
            }
            if items.is_empty() {
                break;
            }
            let t = items.len();
            if let Some(c) = &self.term.ctl {
                items.push(wait_item(c, Control::SIGNALS));
            } else if plain_ctrl_c {
                items.push(wait_item(&self.input, signals::READABLE));
            }
            if wait_many(&mut items, None).is_err() {
                vibe_rt::time::sleep(vibe_rt::time::Duration::from_millis(10));
                continue;
            }
            for k in kids.iter_mut().flatten() {
                k.read_control();
            }
            if items.len() == t || items[t].observed == 0 {
                continue;
            }
            let ev = if self.term.ctl.is_some() {
                self.control()
            } else {
                let mut buf = [0u8; 64];
                match self.input.try_read(&mut buf) {
                    Ok(n) => match buf[..n].iter().position(|&b| b == 0x03) {
                        // In-band, so exact: what was typed before it is dropped, what
                        // follows is kept.
                        Some(i) => {
                            self.pending.clear();
                            self.pending.extend_from_slice(&buf[i + 1..n]);
                            Some(Input::Interrupt)
                        }
                        None => {
                            self.pending.extend_from_slice(&buf[..n]);
                            None
                        }
                    },
                    Err(_) => None,
                }
            };
            let live = kids
                .iter_mut()
                .zip(codes.iter())
                .filter(|(_, c)| c.is_none())
                .filter_map(|(k, _)| k.as_mut());
            match ev {
                Some(Input::Interrupt) => {
                    let (mut killed, mut delivered) = (false, false);
                    for k in live {
                        match k.interrupt() {
                            Interrupted::Killed => killed = true,
                            Interrupted::Delivered => delivered = true,
                        }
                    }
                    // The job is over: what was typed ahead for it or for the shell is
                    // dropped (before the `^C` that tells the terminal it was handled). A
                    // program that caught the Ctrl-C keeps reading the queue: its call.
                    if killed && !delivered && self.term.ctl.is_some() {
                        self.discard_type_ahead();
                    }
                    if killed && !self.interrupted {
                        self.interrupted = true;
                        out!(self, "^C\n");
                        let _ = self.out.flush();
                    }
                }
                Some(Input::Resized) => {
                    for k in live {
                        k.set_size(self.term.size);
                    }
                }
                Some(Input::Eof) => {
                    // The terminal is gone: so are the programs (like SIGHUP).
                    for k in live {
                        k.kill();
                    }
                    self.interrupted = true;
                }
                Some(Input::Bytes) | None => {}
            }
        }
        let _ = self.out.flush();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Input {
    Bytes,
    Eof,
    Interrupt,
    Resized,
}
