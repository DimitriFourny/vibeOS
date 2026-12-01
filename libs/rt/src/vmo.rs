//! Memory objects and mappings.

use vibe_abi::{VmoInfo, info, vm};

use crate::error::Result;
use crate::handle::{AsHandle, Handle, object_info};
use crate::sys;

/// A virtual memory object (anonymous memory committed on first touch, or file pages).
#[derive(Debug)]
pub struct Vmo(Handle);

/// `Vmo::map` protection flags.
pub use vibe_abi::vm::{EXEC, READ, WRITE};

impl Vmo {
    /// Anonymous zero-filled memory of `size` bytes (rounded up to pages).
    pub fn create(size: usize) -> Result<Vmo> {
        // SAFETY: fresh handle owned by us.
        sys::vmo_create(size).map(|h| Vmo(unsafe { Handle::from_raw(h) }))
    }

    pub fn from_handle(h: Handle) -> Self {
        Vmo(h)
    }

    pub fn into_handle(self) -> Handle {
        self.0
    }

    pub fn info(&self) -> Result<VmoInfo> {
        object_info(self.0.raw(), info::VMO)
    }

    pub fn size(&self) -> Result<usize> {
        self.info().map(|i| i.size as usize)
    }

    /// Maps `len` bytes from `offset` with `prot` (`READ | WRITE | EXEC`, never W and X).
    pub fn map(&self, offset: usize, len: usize, prot: u32) -> Result<Mapping> {
        let addr = sys::vm_map(self.0.raw(), offset, len, prot, 0)?;
        Ok(Mapping {
            addr,
            len: len.next_multiple_of(vm::PAGE_SIZE),
        })
    }

    /// Maps at exactly `addr` (must be free).
    pub fn map_fixed(&self, addr: usize, offset: usize, len: usize, prot: u32) -> Result<Mapping> {
        let addr = sys::vm_map(self.0.raw(), offset, len, prot | vm::FIXED, addr)?;
        Ok(Mapping {
            addr,
            len: len.next_multiple_of(vm::PAGE_SIZE),
        })
    }
}

impl AsHandle for Vmo {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// A mapped range; unmapped on drop.
#[derive(Debug)]
pub struct Mapping {
    addr: usize,
    len: usize,
}

impl Mapping {
    pub fn addr(&self) -> usize {
        self.addr
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.addr as *const u8
    }

    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.addr as *mut u8
    }

    /// # Safety
    /// The memory may be shared with other mappings/processes: the caller must ensure nobody
    /// writes it while the slice is alive (or accept racy contents of plain bytes).
    pub unsafe fn as_slice(&self) -> &[u8] {
        // SAFETY: the range is mapped readable for the lifetime of `self`.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.len) }
    }

    /// # Safety
    /// As [`as_slice`](Self::as_slice), and the mapping must be writable.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn as_mut_slice(&self) -> &mut [u8] {
        // SAFETY: guaranteed by the caller.
        unsafe { core::slice::from_raw_parts_mut(self.as_mut_ptr(), self.len) }
    }

    pub fn protect(&self, prot: u32) -> Result<()> {
        sys::vm_protect(self.addr, self.len, prot).map(|_| ())
    }

    /// Keeps the mapping forever.
    pub fn leak(self) -> (usize, usize) {
        let r = (self.addr, self.len);
        core::mem::forget(self);
        r
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let _ = sys::vm_unmap(self.addr, self.len);
    }
}
