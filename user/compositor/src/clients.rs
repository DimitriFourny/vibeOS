//! Connected clients: their channel, the buffers they attached (mapped read-only), and an
//! outbox for events their channel could not take yet.
//!
//! Robustness rules (the compositor must never block on, or crash because of, a client):
//! * reads are bounded per client per loop iteration ([`READ_BUDGET`]) and commits per
//!   frame ([`COMMIT_BUDGET`]): a client over its commit budget is not read again until the
//!   next frame, so a commit flood back-pressures the flooder through its full channel;
//! * writes never block: a full channel queues encoded events in the outbox (flushed on
//!   `WRITABLE`); more than [`OUTBOX_MAX`] queued events disconnects the client;
//! * attached buffers are validated against the real VMO size and mapped read-only; pixels
//!   are copied out with volatile loads (the client may be drawing concurrently).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use vibe_rt::channel::Channel;
use vibe_rt::vmo::{self, Mapping, Vmo};
use vibe_rt::{Error, Handle};
use vibe_wm::{ClientId, ClientMemory};

/// Messages read from one client per loop iteration.
pub const READ_BUDGET: u32 = 32;
/// Commits accepted from one client per composited frame.
pub const COMMIT_BUDGET: u32 = 8;
/// Undeliverable events queued per client before it is disconnected.
pub const OUTBOX_MAX: usize = 512;

/// A buffer the client attached: its VMO handle (the engine knows it by `raw`) and, if it
/// validated, a read-only mapping of `bytes` bytes.
pub struct Buffer {
    pub raw: u32,
    // Dropped after `map` (field order): unmap, then close the handle.
    map: Option<Mapping>,
    _vmo: Vmo,
    bytes: usize,
}

impl Buffer {
    /// Takes ownership of an attached handle and maps it if it is a VMO of at least
    /// `stride * height` pixels (`w <= stride`). Otherwise the buffer is kept unmapped (so
    /// the engine's later `ReleaseBuffer` closes it) and `false` is returned.
    pub fn attach(handle: Handle, w: u32, h: u32, stride: u32) -> (Buffer, bool) {
        let raw = handle.raw();
        let vmo = Vmo::from_handle(handle);
        let need = (stride as usize)
            .checked_mul(h as usize)
            .and_then(|p| p.checked_mul(4))
            .filter(|&b| w >= 1 && h >= 1 && stride >= w && b <= vibe_rt::abi::limits::VMO_MAX);
        // `info` fails with WRONG_TYPE for anything but a VMO.
        let size = vmo.info().map_or(0, |i| i.size as usize);
        let map = need
            .filter(|&n| size >= n)
            .and_then(|n| vmo.map(0, n, vmo::READ).ok());
        let ok = map.is_some();
        (
            Buffer {
                raw,
                map,
                _vmo: vmo,
                bytes: if ok { need.unwrap_or(0) } else { 0 },
            },
            ok,
        )
    }
}

pub struct Client {
    pub id: ClientId,
    pub ch: Channel,
    pub pid: u64,
    pub buffers: Vec<Buffer>,
    pub outbox: VecDeque<Vec<u8>>,
    /// Commits read since the last composited frame.
    pub commits: u32,
    /// Set when the client must be dropped at the end of the loop iteration.
    pub dead: bool,
}

impl Client {
    pub fn new(id: ClientId, ch: Channel, pid: u64) -> Client {
        Client {
            id,
            ch,
            pid,
            buffers: Vec::new(),
            outbox: VecDeque::new(),
            commits: 0,
            dead: false,
        }
    }

    /// True while the client may be read (not dead, under its commit budget).
    pub fn readable(&self) -> bool {
        !self.dead && self.commits < COMMIT_BUDGET
    }

    /// Sends an encoded event, queueing it if the channel is full. Never blocks.
    pub fn send(&mut self, bytes: &[u8]) {
        if self.dead {
            return;
        }
        if self.outbox.is_empty() {
            match self.ch.write(bytes, &mut Vec::new()) {
                Ok(()) => return,
                Err(Error::SHOULD_WAIT) => {}
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        if self.outbox.len() >= OUTBOX_MAX {
            vibe_rt::println!(
                "compositor: client {} (pid {}) is not reading its events, disconnecting",
                self.id.0,
                self.pid
            );
            self.dead = true;
            self.outbox.clear();
            return;
        }
        self.outbox.push_back(Vec::from(bytes));
    }

    /// Writes queued events until the channel is full again.
    pub fn flush(&mut self) {
        while let Some(m) = self.outbox.front() {
            match self.ch.write(m, &mut Vec::new()) {
                Ok(()) => {
                    self.outbox.pop_front();
                }
                Err(Error::SHOULD_WAIT) => return,
                Err(_) => {
                    self.dead = true;
                    self.outbox.clear();
                    return;
                }
            }
        }
    }

    pub fn release(&mut self, raw: u32) {
        self.buffers.retain(|b| b.raw != raw);
    }
}

/// Copies `dst.len()` pixels from shared memory at `src` with volatile loads, 16 bytes at a
/// time (the compiler may not assume the memory is stable, and the client may be writing it).
///
/// # Safety
/// `src .. src + dst.len()` must be mapped readable for the duration of the call.
unsafe fn copy_shared(src: *const u32, dst: &mut [u32]) {
    let n = dst.len();
    let mut i = 0;
    while i + 4 <= n {
        // SAFETY: in bounds per the caller's contract; `[u32; 4]` only needs 4-byte alignment,
        // which `src` (a page-aligned mapping plus a whole number of pixels) has.
        let v = unsafe { core::ptr::read_volatile(src.add(i) as *const [u32; 4]) };
        dst[i..i + 4].copy_from_slice(&v);
        i += 4;
    }
    while i < n {
        // SAFETY: as above.
        dst[i] = unsafe { core::ptr::read_volatile(src.add(i)) };
        i += 1;
    }
}

/// The engine's view of client memory: bounds-checked reads from the mapped buffers.
pub struct Memory<'a>(pub &'a [Client]);

impl ClientMemory for Memory<'_> {
    fn read(&self, client: ClientId, buffer: u32, offset: usize, dst: &mut [u32]) -> bool {
        let Some(c) = self.0.iter().find(|c| c.id == client) else {
            return false;
        };
        let Some(b) = c.buffers.iter().find(|b| b.raw == buffer) else {
            return false;
        };
        let Some(map) = &b.map else { return false };
        let in_bounds = offset
            .checked_add(dst.len())
            .and_then(|end| end.checked_mul(4))
            .is_some_and(|end| end <= b.bytes);
        if !in_bounds {
            return false;
        }
        // SAFETY: `[offset, offset + len)` pixels lie inside the `b.bytes`-byte read-only
        // mapping, which lives as long as `b` (borrowed for this call).
        unsafe { copy_shared((map.as_ptr() as *const u32).add(offset), dst) };
        true
    }
}
