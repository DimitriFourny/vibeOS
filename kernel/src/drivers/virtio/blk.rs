//! virtio-blk: one request queue, several requests in flight from different threads.
//!
//! Each request uses a small slot (16-byte header + status byte) from a preallocated DMA page,
//! so the I/O path allocates nothing. Data buffers are translated page by page to physical
//! segments (merged when contiguous, which is the common case for heap buffers).

use alloc::string::String;
use alloc::sync::Arc;

use crate::drivers::block::{self, BlockDevice, BlockError};
use crate::info;
use crate::mm::{PAGE_SIZE, VirtAddr, vm};
use crate::sync::{Semaphore, SpinLock};

use super::dma::DmaBuf;
use super::mmio::feature;
use super::{Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, register_irq};

pub const DRIVER: Driver = Driver {
    device_id: device_id::BLOCK,
    name: "virtio-blk",
    probe,
};

const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;

const CFG_CAPACITY: usize = 0;
const CFG_SEG_MAX: usize = 12;
const CFG_BLK_SIZE: usize = 20;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;

const S_OK: u8 = 0;
const S_UNSUPP: u8 = 2;

const SECTOR: usize = 512;
/// Concurrent requests (slots in the header page).
const SLOTS: usize = 32;
const SLOT_SIZE: usize = 32;
/// Data segments per request; requests are split at `(MAX_SEGS - 1)` pages so that any buffer
/// alignment fits.
const MAX_SEGS: usize = 33;

pub struct VirtioBlk {
    t: Transport,
    vq: Virtqueue,
    name: String,
    sectors: u64,
    block_size: usize,
    ro: bool,
    flush: bool,
    max_segs: usize,
    hdrs: DmaBuf,
    free: SpinLock<u32>,
    slots: Semaphore,
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    let f = t.negotiate(feature::RING_EVENT_IDX | F_SEG_MAX | F_RO | F_BLK_SIZE | F_FLUSH)?;
    let (sectors, seg_max, bs) = t.read_config(|t| {
        (
            t.config_read64(CFG_CAPACITY),
            t.config_read32(CFG_SEG_MAX),
            t.config_read32(CFG_BLK_SIZE),
        )
    });
    let block_size = if f & F_BLK_SIZE != 0 && bs >= 512 && bs.is_power_of_two() {
        bs as usize
    } else {
        SECTOR
    };
    let max_segs = if f & F_SEG_MAX != 0 && seg_max > 0 {
        (seg_max as usize).min(MAX_SEGS)
    } else {
        MAX_SEGS
    };
    let vq = t.setup_queue(0, 256)?;
    let hdrs = DmaBuf::new(SLOTS * SLOT_SIZE).ok_or(VirtioError::NoMemory)?;
    // A chain is header + segments + status and must fit in the ring.
    let max_segs = max_segs.min(vq.size() as usize - 2).max(2);
    let dev = Arc::new(VirtioBlk {
        t,
        vq,
        name: block::next_name(),
        sectors,
        block_size,
        ro: f & F_RO != 0,
        flush: f & F_FLUSH != 0,
        max_segs,
        hdrs,
        free: SpinLock::new(u32::MAX),
        slots: Semaphore::new(SLOTS as isize),
    });
    // The registry keeps one reference forever; the IRQ context borrows it.
    let ctx: &'static VirtioBlk = {
        let p = Arc::into_raw(dev.clone());
        // SAFETY: the strong count leaked by `into_raw` is never released, so the pointee
        // lives for the rest of the kernel's life.
        unsafe { &*p }
    };
    register_irq(&ctx.t, blk_irq, ctx)?;
    ctx.t.driver_ok();
    info!(
        "virtio-blk: {} {} MiB ({} x {} B blocks){}{}",
        dev.name,
        (sectors * SECTOR as u64) >> 20,
        dev.num_blocks(),
        block_size,
        if dev.ro { ", read-only" } else { "" },
        if dev.flush { ", flush" } else { "" }
    );
    block::register(dev);
    Ok(())
}

fn blk_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a permanently leaked `VirtioBlk`.
    let d: &VirtioBlk = unsafe { irq_ctx(ctx) };
    d.t.ack_interrupt();
    d.vq.complete_irq();
}

/// Physical segments of a kernel buffer, merged when contiguous.
fn segments(va: usize, len: usize, out: &mut [(u64, u32)]) -> Result<usize, BlockError> {
    let mut n = 0;
    let mut off = 0;
    while off < len {
        let a = va + off;
        let chunk = (PAGE_SIZE - a % PAGE_SIZE).min(len - off);
        let pa = vm::virt_to_phys(VirtAddr::new(a))
            .ok_or(BlockError::Unsupported)?
            .as_u64();
        if n > 0 && out[n - 1].0 + out[n - 1].1 as u64 == pa {
            out[n - 1].1 += chunk as u32;
        } else {
            if n == out.len() {
                return Err(BlockError::Unsupported);
            }
            out[n] = (pa, chunk as u32);
            n += 1;
        }
        off += chunk;
    }
    Ok(n)
}

impl VirtioBlk {
    /// One request: `data` is `(va, len, device_writes)`.
    fn request(
        &self,
        ty: u32,
        sector: u64,
        data: Option<(usize, usize, bool)>,
    ) -> Result<(), BlockError> {
        let mut segs = [(0u64, 0u32); MAX_SEGS];
        let nseg = match data {
            Some((va, len, _)) => segments(va, len, &mut segs[..self.max_segs])?,
            None => 0,
        };
        self.slots.acquire();
        let slot = {
            let mut f = self.free.lock();
            let s = f.trailing_zeros() as usize;
            *f &= !(1 << s);
            s
        };
        let off = slot * SLOT_SIZE;
        self.hdrs.write::<u32>(off, ty);
        self.hdrs.write::<u32>(off + 4, 0);
        self.hdrs.write::<u64>(off + 8, sector);
        self.hdrs.write::<u8>(off + 16, 0xff);
        let mut bufs = [Buf::out(self.hdrs.pa(off), 16); MAX_SEGS + 2];
        let writes = data.is_some_and(|d| d.2);
        for (i, &(pa, len)) in segs[..nseg].iter().enumerate() {
            bufs[1 + i] = Buf {
                pa: crate::mm::PhysAddr::new(pa as usize),
                len,
                writable: writes,
            };
        }
        bufs[1 + nseg] = Buf::inp(self.hdrs.pa(off + 16), 1);
        let r = self.vq.add_blocking(&bufs[..nseg + 2], slot).map(|h| {
            self.vq.kick();
            self.vq.wait(h);
        });
        let status = self.hdrs.read::<u8>(off + 16);
        *self.free.lock() |= 1 << slot;
        self.slots.release();
        match (r, status) {
            (Err(_), _) => Err(BlockError::Io),
            (Ok(()), S_OK) => Ok(()),
            (Ok(()), S_UNSUPP) => Err(BlockError::Unsupported),
            _ => Err(BlockError::Io),
        }
    }

    /// Splits a transfer into requests of at most `max_segs - 1` pages.
    fn transfer(&self, ty: u32, lba: u64, va: usize, len: usize) -> Result<(), BlockError> {
        let chunk = (self.max_segs - 1) * PAGE_SIZE;
        let mut sector = lba * (self.block_size / SECTOR) as u64;
        let mut off = 0;
        while off < len {
            let n = chunk.min(len - off);
            self.request(ty, sector, Some((va + off, n, ty == T_IN)))?;
            sector += (n / SECTOR) as u64;
            off += n;
        }
        Ok(())
    }
}

impl BlockDevice for VirtioBlk {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> usize {
        self.block_size
    }

    fn num_blocks(&self) -> u64 {
        self.sectors / (self.block_size / SECTOR) as u64
    }

    fn read_only(&self) -> bool {
        self.ro
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.transfer(T_IN, lba, buf.as_mut_ptr() as usize, buf.len())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.ro {
            return Err(BlockError::ReadOnly);
        }
        block::check_range(self, lba, buf.len())?;
        self.transfer(T_OUT, lba, buf.as_ptr() as usize, buf.len())
    }

    fn flush(&self) -> Result<(), BlockError> {
        if !self.flush {
            return Ok(());
        }
        self.request(T_FLUSH, 0, None)
    }
}
