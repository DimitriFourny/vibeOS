//! Block devices: the [`BlockDevice`] trait and a registry the filesystem layer looks devices up
//! in. Requests are synchronous for the caller (it sleeps until the device interrupt completes
//! them); several threads may have requests in flight on the same device at once.
//!
//! Buffers are kernel memory (heap, direct map, kernel stacks or vmap); a request is split into
//! physically contiguous segments internally. User buffers must be copied in first.

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::sync::SpinLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockError {
    /// `lba + blocks` beyond the end of the device.
    OutOfRange,
    /// Buffer length not a multiple of the block size.
    Unaligned,
    ReadOnly,
    /// The device reported an I/O error.
    Io,
    Unsupported,
    NoMemory,
}

pub trait BlockDevice: Send + Sync {
    /// Short unique name (`vda`, `vdb`, ...).
    fn name(&self) -> &str;
    /// Logical block size in bytes (a power of two, >= 512).
    fn block_size(&self) -> usize;
    fn num_blocks(&self) -> u64;
    fn read_only(&self) -> bool;
    /// Reads `buf.len() / block_size()` blocks starting at `lba`.
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    /// Writes `buf.len() / block_size()` blocks starting at `lba`.
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError>;
    /// Makes completed writes durable (no-op on write-through devices).
    fn flush(&self) -> Result<(), BlockError>;
}

static DEVICES: SpinLock<Vec<Arc<dyn BlockDevice>>> = SpinLock::new(Vec::new());

pub fn register(dev: Arc<dyn BlockDevice>) {
    DEVICES.lock().push(dev);
}

/// All block devices, in discovery order.
pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    DEVICES.lock().clone()
}

pub fn find(name: &str) -> Option<Arc<dyn BlockDevice>> {
    DEVICES.lock().iter().find(|d| d.name() == name).cloned()
}

/// Next free `vdX` name.
pub fn next_name() -> alloc::string::String {
    let n = DEVICES.lock().len();
    alloc::format!("vd{}", (b'a' + (n % 26) as u8) as char)
}

/// Checks a request against a device's geometry; returns the block count.
pub fn check_range(dev: &dyn BlockDevice, lba: u64, len: usize) -> Result<u64, BlockError> {
    let bs = dev.block_size();
    if !len.is_multiple_of(bs) {
        return Err(BlockError::Unaligned);
    }
    let n = (len / bs) as u64;
    match lba.checked_add(n) {
        Some(end) if end <= dev.num_blocks() => Ok(n),
        _ => Err(BlockError::OutOfRange),
    }
}
