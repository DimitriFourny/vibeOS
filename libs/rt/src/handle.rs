//! Owned kernel handles (closed on drop) and waiting on signals.

use core::mem::{MaybeUninit, size_of};

use vibe_abi::{HandleInfo, WaitItem, info};

use crate::error::{Error, Result};
use crate::sys;
use crate::time::Instant;

/// An owned handle; closed when dropped.
#[derive(PartialEq, Eq, Debug)]
pub struct Handle(u32);

impl Handle {
    /// Takes ownership of a raw handle value.
    ///
    /// # Safety
    /// `raw` must be a handle of this process that nothing else will close.
    pub const unsafe fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub fn raw(&self) -> u32 {
        self.0
    }

    /// Gives up ownership without closing.
    pub fn into_raw(self) -> u32 {
        let h = self.0;
        core::mem::forget(self);
        h
    }

    /// A new handle to the same object with `rights` (`vibe_abi::rights::SAME` keeps them).
    pub fn duplicate(&self, rights: u32) -> Result<Handle> {
        sys::handle_duplicate(self.0, rights).map(Handle)
    }

    pub fn info(&self) -> Result<HandleInfo> {
        object_info(self.0, info::HANDLE)
    }

    /// Blocks until any of `signals` is asserted (or `deadline`); returns the observed signals.
    pub fn wait(&self, signals: u32, deadline: Option<Instant>) -> Result<u32> {
        let mut it = [WaitItem {
            handle: self.0,
            signals,
            ..Default::default()
        }];
        match wait_many(&mut it, deadline) {
            Ok(_) => Ok(it[0].observed),
            Err(e) => Err(e),
        }
    }

    /// Current signals without blocking.
    pub fn signals(&self) -> Result<u32> {
        let mut it = [WaitItem {
            handle: self.0,
            signals: u32::MAX,
            ..Default::default()
        }];
        match sys::object_wait_many(it.as_mut_ptr(), 1, 0) {
            Ok(_) | Err(Error::TIMED_OUT) => Ok(it[0].observed),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = sys::handle_close(self.0);
    }
}

/// Fills a `T` through `OBJECT_INFO`.
pub fn object_info<T: Copy>(h: u32, topic: u32) -> Result<T> {
    let mut v = MaybeUninit::<T>::uninit();
    sys::object_info(h, topic, v.as_mut_ptr() as *mut u8, size_of::<T>())?;
    // SAFETY: the kernel wrote a complete `T` (it fails otherwise); ABI info structs are plain
    // integers.
    Ok(unsafe { v.assume_init() })
}

/// Blocks until at least one item is satisfied; returns how many are. `observed` is filled in
/// for every item (also on `TIMED_OUT`).
pub fn wait_many(items: &mut [WaitItem], deadline: Option<Instant>) -> Result<usize> {
    let d = deadline.map_or(vibe_abi::DEADLINE_INFINITE, |d| d.as_nanos());
    sys::object_wait_many(items.as_mut_ptr(), items.len(), d).map(|n| n as usize)
}

/// Implemented by typed handle wrappers.
pub trait AsHandle {
    fn as_handle(&self) -> &Handle;
    fn raw(&self) -> u32 {
        self.as_handle().raw()
    }
}

impl AsHandle for Handle {
    fn as_handle(&self) -> &Handle {
        self
    }
}

/// A wait item for `h` (helper for [`wait_many`]).
pub fn wait_item(h: &impl AsHandle, signals: u32) -> WaitItem {
    WaitItem {
        handle: h.raw(),
        signals,
        ..Default::default()
    }
}
