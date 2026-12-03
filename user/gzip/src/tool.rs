//! What `gzip`, `tar` and `unzip` share on vibeOS: the streams and messages, Ctrl-C, files
//! written under a temporary name and renamed into place, error text.
//!
//! **Output**: data (`gzip -c`) and text go to startup handle 1, in order; text is buffered
//! and flushed before data and at exit. Messages ([`Ui::msg`]) go to the error stream when
//! the parent declared one (`vibe_rt::process::take_stderr`, each written whole at once),
//! else with the output, in order (`vibe_rt::cli`'s rule).
//!
//! **Ctrl-C**: [`Ui::catch_interrupts`] asks the terminal to deliver it instead of killing the
//! program, which then checks [`Ui::interrupted`] between chunks and removes its temporary
//! file. Used only while a temporary file exists (gzip: file to file; tar: extracting).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use vibe_rt::Error;
use vibe_rt::fs::File;
use vibe_rt::io::Stream;
use vibe_rt::tty::{Control, Notice};

/// I/O chunk size.
pub const BUF: usize = 64 * 1024;

/// Why an operation failed.
#[derive(Debug)]
pub enum Fail {
    Sys(Error),
    Flate(vibe_flate::Error),
    /// A message for the user.
    Msg(String),
    Interrupted,
    /// The output stream is gone (e.g. `zcat x.gz | head`): stop quietly.
    Closed,
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        if e == Error::PEER_CLOSED {
            Fail::Closed
        } else {
            Fail::Sys(e)
        }
    }
}

impl From<vibe_flate::Error> for Fail {
    fn from(e: vibe_flate::Error) -> Fail {
        Fail::Flate(e)
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Sys(e) => f.write_str(describe(*e)),
            Fail::Flate(e) => write!(f, "{e}"),
            Fail::Msg(m) => f.write_str(m),
            Fail::Interrupted => f.write_str("interrupted"),
            Fail::Closed => f.write_str("output closed"),
        }
    }
}

/// Text for a system error.
pub fn describe(e: Error) -> &'static str {
    match e {
        Error::NOT_FOUND => "no such file or directory",
        Error::ALREADY_EXISTS => "file exists",
        Error::NO_SPACE => "no space left on the disk",
        Error::IS_DIR => "is a directory",
        Error::NOT_DIR => "not a directory",
        Error::ACCESS => "access denied",
        Error::READ_ONLY => "read-only file system",
        Error::NAME_TOO_LONG => "name too long",
        Error::NOT_EMPTY => "directory not empty",
        Error::IO => "I/O error",
        e => e.name(),
    }
}

/// The program's streams, messages and Ctrl-C.
pub struct Ui {
    prog: &'static str,
    out: Option<Stream>,
    /// The declared error stream, if any.
    err: Option<Stream>,
    text: Vec<u8>,
    ctl: Option<Control>,
    catching: bool,
    /// The output stream failed (gone): nothing more is written.
    dead: bool,
}

impl Ui {
    /// Takes startup handles 0 (input) and 1 (output), the terminal control channel and the
    /// error stream.
    pub fn take(prog: &'static str) -> (Ui, Option<Stream>) {
        let input = vibe_rt::process::take_startup_handle(0).and_then(|h| Stream::new(h).ok());
        let out = vibe_rt::process::take_startup_handle(1).and_then(|h| Stream::new(h).ok());
        let ui = Ui {
            prog,
            out,
            err: vibe_rt::process::take_stderr().and_then(|h| Stream::new(h).ok()),
            text: Vec::new(),
            ctl: Control::from_startup(),
            catching: false,
            dead: false,
        };
        (ui, input)
    }

    /// Text to the output (buffered).
    pub fn print(&mut self, s: &str) {
        self.text.extend_from_slice(s.as_bytes());
        if self.text.len() >= 4096 {
            self.flush();
        }
    }

    pub fn printf(&mut self, args: fmt::Arguments) {
        let _ = fmt::Write::write_fmt(&mut TextSink(self), args);
    }

    /// `prog: message`, flushed at once.
    pub fn msg(&mut self, args: fmt::Arguments) {
        self.msg_then(args, "");
    }

    /// `prog: message` then `tail` (a usage text), one message.
    pub fn msg_then(&mut self, args: fmt::Arguments, tail: &str) {
        if let Some(e) = &mut self.err {
            let m = format!("{}: {args}\n{tail}", self.prog);
            // A closed error stream drops the message.
            let _ = e.write(m.as_bytes());
            return;
        }
        self.print(self.prog);
        self.print(": ");
        self.printf(args);
        self.print("\n");
        self.print(tail);
        self.flush();
    }

    pub fn flush(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let t = core::mem::take(&mut self.text);
        match &mut self.out {
            Some(s) if !self.dead => {
                if s.write(&t).is_err() {
                    self.dead = true;
                }
            }
            Some(_) => {}
            None => {
                for c in t.chunks(vibe_rt::abi::limits::DEBUG_WRITE_MAX) {
                    let _ = vibe_rt::sys::debug_write(c);
                }
            }
        }
        self.text = t;
        self.text.clear();
    }

    /// Data to the output (after any buffered text).
    pub fn data(&mut self, d: &[u8]) -> Result<(), Fail> {
        self.flush();
        if self.dead {
            return Err(Fail::Closed);
        }
        match &mut self.out {
            Some(s) => s.write(d).map_err(|e| {
                self.dead = true;
                Fail::from(e)
            }),
            None => Err(Fail::Msg(String::from("no output stream"))),
        }
    }

    /// Ctrl-C is delivered to [`Ui::interrupted`] instead of ending the program.
    pub fn catch_interrupts(&mut self) {
        if !self.catching {
            self.catching = self
                .ctl
                .as_ref()
                .is_some_and(|c| c.send(Notice::CatchInterrupt(true)).is_ok());
        }
    }

    /// Ctrl-C was pressed (or the terminal went away) since the last call.
    pub fn interrupted(&mut self) -> bool {
        if !self.catching {
            return false;
        }
        let Some(c) = &mut self.ctl else {
            return false;
        };
        loop {
            match c.try_recv() {
                Ok(Some(Notice::Interrupt)) => return true,
                Ok(Some(_)) => {}
                Ok(None) => return false,
                Err(_) => return true,
            }
        }
    }

    pub fn check(&mut self) -> Result<(), Fail> {
        if self.interrupted() {
            Err(Fail::Interrupted)
        } else {
            Ok(())
        }
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        self.flush();
    }
}

struct TextSink<'a>(&'a mut Ui);

impl fmt::Write for TextSink<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.print(s);
        Ok(())
    }
}

/// A file being written under a temporary name in its final directory; removed when dropped
/// unless [`Temp::commit`] renamed it into place. So an interrupted, failed or refused
/// extraction leaves no partial file behind, and an existing file is replaced atomically.
pub struct Temp {
    path: String,
    file: Option<File>,
}

impl Temp {
    /// A new empty file next to `target` (`.PID-N.part`).
    pub fn beside(target: &str) -> Result<Temp, Error> {
        let dir = match target.rsplit_once('/') {
            Some((d, _)) => format!("{d}/"),
            None => String::new(),
        };
        let pid = vibe_rt::process::pid();
        for n in 0..1000 {
            let path = format!("{dir}.{pid}-{n}.part");
            match File::create_new(&path) {
                Ok(f) => {
                    return Ok(Temp {
                        path,
                        file: Some(f),
                    });
                }
                Err(Error::ALREADY_EXISTS) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Error::ALREADY_EXISTS)
    }

    pub fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("temp file open until commit")
    }

    /// Sets the modification time (seconds since the epoch) and renames the file to
    /// `target`, replacing what is there.
    pub fn commit(mut self, target: &str, mtime: Option<u64>) -> Result<(), Error> {
        if let Some(f) = &self.file
            && let Some(t) = mtime
        {
            let _ = f.set_modified(t.saturating_mul(1_000_000_000));
        }
        self.file = None;
        let r = vibe_rt::fs::rename(&self.path, target);
        if r.is_ok() {
            self.path.clear();
        }
        r
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        self.file = None;
        if !self.path.is_empty() {
            let _ = vibe_rt::fs::remove_file(&self.path);
        }
    }
}

/// A byte source: a file or a stream.
pub enum Src {
    File(File),
    Stream(Stream),
}

impl Src {
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        match self {
            Src::File(f) => f.read(buf),
            Src::Stream(s) => s.read(buf),
        }
    }

    /// Fills `buf` as far as the source allows; returns the bytes read (short only at the end).
    pub fn read_full(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut n = 0;
        while n < buf.len() {
            match self.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        Ok(n)
    }
}
