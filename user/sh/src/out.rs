//! Buffered output: one write (one channel message) per batch instead of one per formatted
//! fragment. Flushed before the shell blocks, before it starts a program, and when large.

use alloc::vec::Vec;
use core::fmt;

use vibe_rt::Result;
use vibe_rt::io::Stream;

const FLUSH_AT: usize = 32 * 1024;

pub struct Out {
    s: Stream,
    buf: Vec<u8>,
    /// Last byte written (to know whether the output ends a line).
    pub last: u8,
}

impl Out {
    pub fn new(s: Stream) -> Out {
        Out {
            s,
            buf: Vec::new(),
            last: b'\n',
        }
    }

    pub fn stream(&self) -> &Stream {
        &self.s
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        if let Some(&b) = data.last() {
            self.last = b;
        }
        if self.buf.is_empty() && data.len() >= FLUSH_AT {
            return self.s.write(data);
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() >= FLUSH_AT {
            return self.flush();
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let r = self.s.write(&self.buf);
        self.buf.clear();
        r
    }
}

impl fmt::Write for Out {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}
