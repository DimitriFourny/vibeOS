//! RAM block device: a volatile disk backed by frames from the frame allocator.
//!
//! Temporary stand-in for a real data disk on machines without one (the phone): enabled by
//! the `ramdata=<MiB>` boot argument, see [`crate::fs::disk::mount_data`]. Everything stored on
//! it is lost at reboot.
//!
//! The backing store is a few large runs of contiguous frames ([`PhysPages`]) reached through
//! the direct map, so the kernel heap is not involved. The size is clamped to a quarter of the
//! free RAM.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::block::{self, BlockDevice, BlockError};
use crate::mm::PAGE_SIZE;
use crate::mm::frame::{self, PhysPages};
use crate::sync::SpinLock;
use crate::{info, warn};

const BLOCK_SIZE: usize = 512;

pub struct RamBlock {
    name: String,
    /// Backing runs, in device order; the lock serialises all copies.
    chunks: SpinLock<Vec<PhysPages>>,
    bytes: usize,
}

impl RamBlock {
    /// Allocates a zeroed device of `bytes` (rounded up to whole pages). `None`: no memory.
    pub fn new(name: String, bytes: usize) -> Option<Arc<RamBlock>> {
        let mut want = bytes.div_ceil(PAGE_SIZE);
        if want == 0 {
            return None;
        }
        let mut chunks = Vec::new();
        let mut pages = 0;
        while want > 0 {
            let Some(run) = PhysPages::zeroed_upto(want) else {
                return None; // earlier runs are freed on drop
            };
            want -= run.count();
            pages += run.count();
            chunks.push(run);
        }
        Some(Arc::new(RamBlock {
            name,
            chunks: SpinLock::new(chunks),
            bytes: pages * PAGE_SIZE,
        }))
    }

    /// Copies between the device (from byte `off`) and `buf`, run by run.
    fn copy(&self, mut off: usize, mut buf: Copy<'_>) {
        let chunks = self.chunks.lock();
        let mut done = 0;
        let total = buf.len();
        for c in chunks.iter() {
            if off >= c.len() {
                off -= c.len();
                continue;
            }
            let n = (c.len() - off).min(total - done);
            // SAFETY: `off + n <= c.len()` bounds the access to the run's frames, which are
            // owned by `self` and mapped in the direct map; the lock excludes other copies.
            let src = unsafe { c.as_mut_ptr().add(off) };
            match &mut buf {
                // SAFETY: `done + n <= total` bounds the buffer; the regions cannot overlap
                // (frames vs. caller slice).
                Copy::Read(b) => unsafe {
                    core::ptr::copy_nonoverlapping(src, b[done..].as_mut_ptr(), n)
                },
                // SAFETY: as above.
                Copy::Write(b) => unsafe {
                    core::ptr::copy_nonoverlapping(b[done..].as_ptr(), src, n)
                },
            }
            done += n;
            off = 0;
            if done == total {
                break;
            }
        }
    }
}

enum Copy<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl Copy<'_> {
    fn len(&self) -> usize {
        match self {
            Copy::Read(b) => b.len(),
            Copy::Write(b) => b.len(),
        }
    }
}

impl BlockDevice for RamBlock {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }
    fn num_blocks(&self) -> u64 {
        (self.bytes / BLOCK_SIZE) as u64
    }
    fn read_only(&self) -> bool {
        false
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.copy(lba as usize * BLOCK_SIZE, Copy::Read(buf));
        Ok(())
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.copy(lba as usize * BLOCK_SIZE, Copy::Write(buf));
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// Creates and registers the RAM data disk requested by `ramdata=<MiB>` (`0` or absent: none).
/// The size is clamped to a quarter of the free RAM.
pub fn create_from_bootargs() -> Option<Arc<dyn BlockDevice>> {
    let arg = crate::bootargs::value("ramdata")?;
    let Ok(mib) = arg.parse::<usize>() else {
        warn!("ramdisk: ramdata={}: not a number, ignored", arg);
        return None;
    };
    if mib == 0 {
        return None;
    }
    let max = frame::stats().free_pages / 4 * PAGE_SIZE;
    let mut bytes = mib.saturating_mul(1 << 20);
    if bytes > max {
        warn!(
            "ramdisk: ramdata={} MiB clamped to {} MiB (a quarter of free RAM)",
            mib,
            max >> 20
        );
        bytes = max;
    }
    let Some(dev) = RamBlock::new(block::next_name(), bytes) else {
        warn!("ramdisk: out of memory for {} MiB", bytes >> 20);
        return None;
    };
    info!(
        "ramdisk: {} MiB RAM disk {}; /data on it is VOLATILE (lost at reboot)",
        dev.bytes >> 20,
        dev.name
    );
    let dev: Arc<dyn BlockDevice> = dev;
    block::register(dev.clone());
    Some(dev)
}
