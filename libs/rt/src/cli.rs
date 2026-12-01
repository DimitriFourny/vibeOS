//! Command-line program plumbing: the standard streams a shell passes (startup handle 0 =
//! input, 1 = output, then optionally a [`crate::tty`] control channel), buffered output, and
//! Ctrl-C delivery for programs that want to clean up (print a summary) instead of being
//! killed.
//!
//! ```ignore
//! let mut io = vibe_rt::cli::Io::take();
//! let _ = writeln!(io.out, "hello");
//! ```
//!
//! Without startup streams (started by init or a test), output goes to the debug console.

use alloc::vec::Vec;
use core::fmt;

use vibe_abi::obj;

use crate::error::Result;
use crate::handle::{AsHandle, Handle};
use crate::io::Stream;
use crate::tty::{Control, Notice};

/// Buffered standard output (flushed on `\n` when interactive, at 4 KiB, and on drop).
pub struct Out {
    s: Option<Stream>,
    buf: Vec<u8>,
    terminal: bool,
}

impl Out {
    pub fn write_bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
        if self.buf.len() >= 4096 {
            self.flush();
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
                for c in self.buf.chunks(vibe_abi::limits::DEBUG_WRITE_MAX) {
                    let _ = crate::sys::debug_write(c);
                }
            }
        }
        self.buf.clear();
    }

    /// Output goes to a terminal or the console (not a file or a pipe).
    pub fn is_terminal(&self) -> bool {
        self.terminal
    }
}

impl fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_bytes(s.as_bytes());
        if self.terminal && s.contains('\n') {
            self.flush();
        }
        Ok(())
    }
}

impl crate::io::Write for Out {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.write_bytes(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> Result<()> {
        Out::flush(self);
        Ok(())
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        self.flush();
    }
}

/// The streams of this process.
pub struct Io {
    pub out: Out,
    pub input: Option<Stream>,
    ctl: Option<Control>,
}

impl Io {
    /// Takes startup handles 0, 1 and the control channel (once per process).
    pub fn take() -> Io {
        let input = crate::process::take_startup_handle(0).and_then(|h| Stream::new(h).ok());
        let out = crate::process::take_startup_handle(1).and_then(|h| Stream::new(h).ok());
        let terminal = out.as_ref().is_none_or(|s| {
            s.handle()
                .info()
                .is_ok_and(|i| i.obj_type == obj::CHANNEL || i.obj_type == obj::CONSOLE)
        });
        Io {
            out: Out {
                s: out,
                buf: Vec::new(),
                terminal,
            },
            input,
            ctl: Control::from_startup(),
        }
    }

    /// Asks the terminal to deliver Ctrl-C to us ([`Io::interrupted`]) instead of killing
    /// us. `false` if there is no terminal control channel (serial console: Ctrl-C still
    /// kills).
    pub fn catch_interrupts(&self) -> bool {
        self.ctl
            .as_ref()
            .is_some_and(|c| c.send(Notice::CatchInterrupt(true)).is_ok())
    }

    /// The control channel to wait on (with `Control::SIGNALS`) for Ctrl-C.
    pub fn interrupt_handle(&self) -> Option<&Handle> {
        self.ctl.as_ref().map(|c| c.as_handle())
    }

    /// True if Ctrl-C was pressed (or the terminal went away) since the last call.
    pub fn interrupted(&mut self) -> bool {
        let Some(c) = &mut self.ctl else {
            return false;
        };
        loop {
            match c.try_recv() {
                Ok(Some(Notice::Interrupt)) => return true,
                Ok(Some(_)) => {}
                Ok(None) => return false,
                Err(_) => return true, // hang-up
            }
        }
    }
}
