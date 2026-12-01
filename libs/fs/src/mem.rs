//! RAM-backed block device with request counters (tests, benchmarks, image building).

use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::{BlockDevice, Error, Result};

/// A block device in a `Vec<u8>`. Counts requests so benchmarks can report them.
pub struct MemDevice {
    data: RefCell<Vec<u8>>,
    sector: usize,
    ro: bool,
    reads: Cell<u64>,
    writes: Cell<u64>,
    flushes: Cell<u64>,
    read_bytes: Cell<u64>,
    written_bytes: Cell<u64>,
}

/// Request counters of a [`MemDevice`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoCounts {
    /// `read_blocks` calls.
    pub reads: u64,
    /// `write_blocks` calls.
    pub writes: u64,
    /// `flush` calls.
    pub flushes: u64,
    /// Bytes read.
    pub read_bytes: u64,
    /// Bytes written.
    pub written_bytes: u64,
}

impl MemDevice {
    /// A zeroed device of `bytes` bytes (rounded down to sectors) with 512-byte sectors.
    pub fn new(bytes: u64) -> MemDevice {
        Self::from_image(vec![0; bytes as usize])
    }

    /// A device over an existing image.
    pub fn from_image(mut image: Vec<u8>) -> MemDevice {
        image.truncate(image.len() / 512 * 512);
        MemDevice {
            data: RefCell::new(image),
            sector: 512,
            ro: false,
            reads: Cell::new(0),
            writes: Cell::new(0),
            flushes: Cell::new(0),
            read_bytes: Cell::new(0),
            written_bytes: Cell::new(0),
        }
    }

    /// Makes the device refuse writes.
    pub fn set_read_only(&mut self, ro: bool) {
        self.ro = ro;
    }

    /// A copy of the whole image.
    pub fn image(&self) -> Vec<u8> {
        self.data.borrow().clone()
    }

    /// Consumes the device, returning the image.
    pub fn into_image(self) -> Vec<u8> {
        self.data.into_inner()
    }

    /// Direct access to the image (e.g. to corrupt it in tests).
    pub fn with_image<R>(&self, f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
        f(&mut self.data.borrow_mut())
    }

    /// Request counters since creation or the last [`MemDevice::reset_counts`].
    pub fn counts(&self) -> IoCounts {
        IoCounts {
            reads: self.reads.get(),
            writes: self.writes.get(),
            flushes: self.flushes.get(),
            read_bytes: self.read_bytes.get(),
            written_bytes: self.written_bytes.get(),
        }
    }

    /// Zeroes the counters.
    pub fn reset_counts(&self) {
        for c in [&self.reads, &self.writes, &self.flushes, &self.read_bytes, &self.written_bytes] {
            c.set(0);
        }
    }

    fn range(&self, lba: u64, len: usize) -> Result<core::ops::Range<usize>> {
        if !len.is_multiple_of(self.sector) {
            return Err(Error::Io);
        }
        let start = (lba as usize).checked_mul(self.sector).ok_or(Error::Io)?;
        let end = start.checked_add(len).ok_or(Error::Io)?;
        if end > self.data.borrow().len() {
            return Err(Error::Io);
        }
        Ok(start..end)
    }
}

impl BlockDevice for MemDevice {
    fn block_size(&self) -> usize {
        self.sector
    }
    fn num_blocks(&self) -> u64 {
        (self.data.borrow().len() / self.sector) as u64
    }
    fn read_only(&self) -> bool {
        self.ro
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        let r = self.range(lba, buf.len())?;
        buf.copy_from_slice(&self.data.borrow()[r]);
        self.reads.set(self.reads.get() + 1);
        self.read_bytes.set(self.read_bytes.get() + buf.len() as u64);
        Ok(())
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.ro {
            return Err(Error::ReadOnly);
        }
        let r = self.range(lba, buf.len())?;
        self.data.borrow_mut()[r].copy_from_slice(buf);
        self.writes.set(self.writes.get() + 1);
        self.written_bytes.set(self.written_bytes.get() + buf.len() as u64);
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.flushes.set(self.flushes.get() + 1);
        Ok(())
    }
}
