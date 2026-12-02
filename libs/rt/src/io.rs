//! Console output (`print!` / `println!` go to the kernel debug console) and byte streams over
//! handles ([`Stream`]: a console object, a file, or a channel), which is what a shell uses so
//! it can run on the serial console or inside a GUI terminal unchanged.

use alloc::vec::Vec;
use core::fmt;

use vibe_abi::{obj, signals};

use crate::channel::Channel;
use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;

/// Buffers formatted output and writes it with one syscall per line (lines from different
/// processes do not interleave mid-line).
pub struct LineWriter {
    buf: [u8; 256],
    len: usize,
}

impl LineWriter {
    pub const fn new() -> Self {
        Self {
            buf: [0; 256],
            len: 0,
        }
    }

    pub fn flush(&mut self) {
        if self.len > 0 {
            let _ = sys::debug_write(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Default for LineWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Write for LineWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

impl Drop for LineWriter {
    fn drop(&mut self) {
        self.flush();
    }
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let mut w = LineWriter::new();
    let _ = fmt::write(&mut w, args);
}

/// Prints to the debug console.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => { $crate::io::_print(format_args!($($arg)*)) };
}

/// Prints a line to the debug console.
#[macro_export]
macro_rules! println {
    () => { $crate::io::_print(format_args!("\n")) };
    ($($arg:tt)*) => { $crate::io::_print(format_args!("{}\n", format_args!($($arg)*))) };
}

/// Reading bytes (std-like): files, streams, sockets.
pub trait Read {
    /// Reads at least one byte, blocking as needed; `Ok(0)` = end of stream.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;

    /// Fills `buf` completely (`Error::EOF` if the stream ends first).
    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            match self.read(buf)? {
                0 => return Err(Error::EOF),
                n => buf = &mut buf[n..],
            }
        }
        Ok(())
    }

    /// Reads until the end of the stream, appending to `out`; returns the bytes read.
    fn read_to_end(&mut self, out: &mut Vec<u8>) -> Result<usize> {
        let start = out.len();
        let mut chunk = [0u8; 4096];
        loop {
            match self.read(&mut chunk)? {
                0 => return Ok(out.len() - start),
                n => out.extend_from_slice(&chunk[..n]),
            }
        }
    }
}

/// Writing bytes (std-like).
pub trait Write {
    /// Writes some of `buf` (at least one byte unless it is empty); returns how many.
    fn write(&mut self, buf: &[u8]) -> Result<usize>;

    fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            match self.write(buf)? {
                0 => return Err(Error::IO),
                n => buf = &buf[n..],
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        Stream::read(self, buf)
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        Stream::write(self, buf).map(|_| buf.len())
    }
}

impl Read for crate::fs::File {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        crate::fs::File::read(self, buf)
    }
}

impl Write for crate::fs::File {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        crate::fs::File::write(self, buf)
    }
}

/// A bidirectional byte stream over a handle: console (file-like reads/writes), file, or
/// channel (each message carries a chunk of bytes).
pub struct Stream {
    h: Handle,
    kind: u32,
    /// Bytes of a channel message not yet consumed.
    pending: Vec<u8>,
    pos: usize,
}

impl Stream {
    pub fn new(h: Handle) -> Result<Self> {
        let kind = h.info()?.obj_type;
        Ok(Self {
            h,
            kind,
            pending: Vec::new(),
            pos: 0,
        })
    }

    pub fn handle(&self) -> &Handle {
        &self.h
    }

    /// Erases the current channel message's bytes (read or not, the whole allocation) and
    /// drops what was not read yet: for input that may have held a secret.
    pub fn erase_buffered(&mut self) {
        crate::secret::wipe(&mut self.pending);
        self.pos = 0;
    }

    /// Reads available bytes, blocking until at least one is available. `Ok(0)` = end of
    /// stream (peer closed / end of file).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            match self.try_read(buf) {
                Err(Error::SHOULD_WAIT) => {
                    let s = self
                        .h
                        .wait(signals::READABLE | signals::PEER_CLOSED, None)?;
                    if s & signals::READABLE == 0 && s & signals::PEER_CLOSED != 0 {
                        return Ok(0);
                    }
                }
                r => return r,
            }
        }
    }

    /// Non-blocking read: `SHOULD_WAIT` if nothing is available.
    pub fn try_read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.kind == obj::CHANNEL {
            if self.pos >= self.pending.len() {
                let ch = ChannelRef(&self.h);
                let mut handles = Vec::new();
                match ch.read(&mut self.pending, &mut handles) {
                    Ok(()) => self.pos = 0,
                    Err(Error::PEER_CLOSED) => return Ok(0),
                    Err(e) => return Err(e),
                }
            }
            let n = buf.len().min(self.pending.len() - self.pos);
            buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        sys::file_read(self.h.raw(), buf)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.kind == obj::CHANNEL {
            for chunk in data.chunks(vibe_abi::limits::MSG_BYTES_MAX) {
                loop {
                    match sys::channel_write(self.h.raw(), chunk, &[]) {
                        Err(Error::SHOULD_WAIT) => {
                            self.h
                                .wait(signals::WRITABLE | signals::PEER_CLOSED, None)?;
                        }
                        r => {
                            r?;
                            break;
                        }
                    }
                }
            }
            return Ok(());
        }
        let mut done = 0;
        while done < data.len() {
            done += sys::file_write(self.h.raw(), &data[done..])?;
        }
        Ok(())
    }
}

impl fmt::Write for Stream {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

/// Borrowed channel view used by `Stream`.
struct ChannelRef<'a>(&'a Handle);

impl ChannelRef<'_> {
    fn read(&self, buf: &mut Vec<u8>, handles: &mut Vec<Handle>) -> Result<()> {
        Channel::read_raw(self.0.raw(), buf, handles)
    }
}

impl AsHandle for Stream {
    fn as_handle(&self) -> &Handle {
        &self.h
    }
}
