//! Read-only block device abstraction and bounded access helpers.

use alloc::vec::Vec;

use crate::{Error, Result};

/// Minimum supported logical block size in bytes.
pub const MIN_BLOCK_SIZE: usize = 512;
/// Maximum supported logical block size in bytes.
pub const MAX_BLOCK_SIZE: usize = 65_536;

/// Synchronous, read-only block source.
///
/// Every call is bounds-checked against [`BlockSource::block_count`] by [`read_checked`] before
/// reading, and implementations must also enforce bounds against their own backing size.
pub trait BlockSource {
    /// Logical block size in bytes (a power of two in `512..=65536`).
    fn block_size(&self) -> usize;

    /// Total number of addressable blocks in this source.
    fn block_count(&self) -> u64;

    /// Reads `buf.len() / block_size()` contiguous blocks starting at `lba`.
    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<()>;
}

macro_rules! forward_source {
    ($($t:ty),*) => {$(
        impl<T: BlockSource + ?Sized> BlockSource for $t {
            fn block_size(&self) -> usize { (**self).block_size() }
            fn block_count(&self) -> u64 { (**self).block_count() }
            fn read(&self, lba: u64, buf: &mut [u8]) -> Result<()> { (**self).read(lba, buf) }
        }
    )*};
}
forward_source!(&T, alloc::boxed::Box<T>, alloc::sync::Arc<T>, alloc::rc::Rc<T>);

/// Validates `src` geometry, buffer alignment, and LBA bounds, then reads into `buf`.
pub fn read_checked<S: BlockSource + ?Sized>(src: &S, lba: u64, buf: &mut [u8]) -> Result<()> {
    let bs = src.block_size();
    if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&bs) || !bs.is_power_of_two() {
        return Err(Error::Invalid);
    }
    if buf.is_empty() || !buf.len().is_multiple_of(bs) {
        return Err(Error::Invalid);
    }
    let blocks = (buf.len() / bs) as u64;
    let end = lba.checked_add(blocks).ok_or(Error::OutOfRange)?;
    if end > src.block_count() {
        return Err(Error::OutOfRange);
    }
    src.read(lba, buf)
}

/// Bounded sub-range of an existing [`BlockSource`] (e.g., a GPT partition).
pub struct SubSource<S> {
    inner: S,
    start_lba: u64,
    block_count: u64,
}

impl<S: BlockSource> SubSource<S> {
    /// Creates a bounded slice covering `[start_lba .. start_lba + block_count)`.
    pub fn new(inner: S, start_lba: u64, block_count: u64) -> Result<Self> {
        let bs = inner.block_size();
        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&bs) || !bs.is_power_of_two() {
            return Err(Error::Invalid);
        }
        let end = start_lba.checked_add(block_count).ok_or(Error::OutOfRange)?;
        if end > inner.block_count() {
            return Err(Error::OutOfRange);
        }
        Ok(Self { inner, start_lba, block_count })
    }

    /// Returns the underlying block source.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: BlockSource> BlockSource for SubSource<S> {
    fn block_size(&self) -> usize {
        self.inner.block_size()
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        let bs = self.inner.block_size();
        if buf.is_empty() || !buf.len().is_multiple_of(bs) {
            return Err(Error::Invalid);
        }
        let blocks = (buf.len() / bs) as u64;
        let end = lba.checked_add(blocks).ok_or(Error::OutOfRange)?;
        if end > self.block_count {
            return Err(Error::OutOfRange);
        }
        let disk_lba = self.start_lba.checked_add(lba).ok_or(Error::OutOfRange)?;
        read_checked(&self.inner, disk_lba, buf)
    }
}

/// In-memory [`BlockSource`] backed by a byte buffer (primarily for host tests).
#[derive(Clone, Debug)]
pub struct MemBlockSource {
    data: Vec<u8>,
    block_size: usize,
    block_count: u64,
}

impl MemBlockSource {
    /// Wraps `data` with the given `block_size`.
    ///
    /// Note: if `data.len()` is not an exact multiple of `block_size`, `block_count` is floored
    /// (`data.len() / block_size`), so any read past the complete blocks fails with
    /// [`Error::OutOfRange`].
    pub fn new(data: Vec<u8>, block_size: usize) -> Result<Self> {
        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) || !block_size.is_power_of_two() {
            return Err(Error::Invalid);
        }
        let block_count = (data.len() / block_size) as u64;
        Ok(Self { data, block_size, block_count })
    }

    /// Returns an immutable reference to the underlying byte buffer.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Consumes the source and returns the backing byte buffer.
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }
}

impl BlockSource for MemBlockSource {
    fn block_size(&self) -> usize {
        self.block_size
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn read(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() || !buf.len().is_multiple_of(self.block_size) {
            return Err(Error::Invalid);
        }
        let blocks = (buf.len() / self.block_size) as u64;
        let end_lba = lba.checked_add(blocks).ok_or(Error::OutOfRange)?;
        if end_lba > self.block_count {
            return Err(Error::OutOfRange);
        }
        let start = usize::try_from(lba)
            .ok()
            .and_then(|b| b.checked_mul(self.block_size))
            .ok_or(Error::OutOfRange)?;
        let end = start.checked_add(buf.len()).ok_or(Error::OutOfRange)?;
        let slice = self.data.get(start..end).ok_or(Error::OutOfRange)?;
        buf.copy_from_slice(slice);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn mem_bounds_checked() {
        let mut raw = vec![0u8; 4096];
        raw[512..1024].fill(0xAB);
        let src = MemBlockSource::new(raw, 512).unwrap();
        assert_eq!(src.block_size(), 512);
        assert_eq!(src.block_count(), 8);

        let mut buf = [0u8; 512];
        read_checked(&src, 1, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0xAB));

        assert_eq!(read_checked(&src, 8, &mut buf), Err(Error::OutOfRange));
        assert_eq!(read_checked(&src, u64::MAX, &mut buf), Err(Error::OutOfRange));
        let mut bad = [0u8; 100];
        assert_eq!(read_checked(&src, 0, &mut bad), Err(Error::Invalid));
    }

    #[test]
    fn sub_source_bounds() {
        let mut raw = vec![0u8; 512 * 10];
        raw[512 * 4..512 * 5].fill(0xCD);
        let src = MemBlockSource::new(raw, 512).unwrap();
        let sub = SubSource::new(src, 3, 4).unwrap();
        let mut buf = [0u8; 512];
        read_checked(&sub, 1, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0xCD));
        assert_eq!(read_checked(&sub, 4, &mut buf), Err(Error::OutOfRange));
    }
}
