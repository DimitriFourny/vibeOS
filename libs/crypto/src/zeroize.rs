//! Erasing secrets.
//!
//! Construction (as in the `zeroize` crate): every element is cleared with a volatile write,
//! which the compiler may not elide even though the memory is about to die, followed by a
//! `SeqCst` compiler fence so the writes are not reordered after the memory is reused. Secret
//! types call this from `Drop`; [`Zeroizing`] does it for plain buffers.
//!
//! Limits (the same as every library working at this level): copies the compiler made on
//! its own — values moved between stack slots, spilled registers, intermediate field
//! elements inside a scalar multiplication — are not tracked and not erased.

use core::ops::{Deref, DerefMut};
use core::sync::atomic::{Ordering, compiler_fence};

pub trait Zeroize {
    fn zeroize(&mut self);
}

macro_rules! zeroize_int {
    ($($t:ty),*) => {$(
        impl Zeroize for $t {
            #[inline]
            fn zeroize(&mut self) {
                // SAFETY: `self` is a valid, aligned, exclusive reference.
                unsafe { core::ptr::write_volatile(self, 0) };
                compiler_fence(Ordering::SeqCst);
            }
        }
    )*};
}

zeroize_int!(u8, u32, u64, u128, usize, i8);

macro_rules! zeroize_slice {
    ($($t:ty),*) => {$(
        impl Zeroize for [$t] {
            #[inline]
            fn zeroize(&mut self) {
                for x in self.iter_mut() {
                    // SAFETY: each element is a valid, aligned, exclusive reference.
                    unsafe { core::ptr::write_volatile(x, 0) };
                }
                compiler_fence(Ordering::SeqCst);
            }
        }
    )*};
}

zeroize_slice!(u8, u32, u64, u128, i8);

impl<T, const N: usize> Zeroize for [T; N]
where
    [T]: Zeroize,
{
    #[inline]
    fn zeroize(&mut self) {
        self.as_mut_slice().zeroize();
    }
}

/// A value erased when dropped (for temporary secret buffers).
pub struct Zeroizing<T: Zeroize>(T);

impl<T: Zeroize> Zeroizing<T> {
    pub fn new(v: T) -> Self {
        Zeroizing(v)
    }
}

impl<T: Zeroize> Deref for Zeroizing<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Zeroize> DerefMut for Zeroizing<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: Zeroize> Drop for Zeroizing<T> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
