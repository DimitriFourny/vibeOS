//! Physical and virtual address newtypes.

use core::fmt;

use crate::mm::layout::DIRECT_MAP_BASE;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct PhysAddr(usize);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(transparent)]
pub struct VirtAddr(usize);

impl PhysAddr {
    pub const fn new(a: usize) -> Self {
        Self(a)
    }
    pub const fn as_usize(self) -> usize {
        self.0
    }
    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }
    /// Direct-map virtual address of this physical address (RAM only).
    pub const fn to_virt(self) -> VirtAddr {
        VirtAddr(self.0 + DIRECT_MAP_BASE)
    }
    pub const fn add(self, off: usize) -> Self {
        Self(self.0 + off)
    }
    pub const fn align_down(self, a: usize) -> Self {
        Self(self.0 & !(a - 1))
    }
    pub const fn align_up(self, a: usize) -> Self {
        Self((self.0 + a - 1) & !(a - 1))
    }
    pub const fn is_aligned(self, a: usize) -> bool {
        self.0 & (a - 1) == 0
    }
    /// Page frame number.
    pub const fn pfn(self) -> usize {
        self.0 >> 12
    }
    pub const fn from_pfn(pfn: usize) -> Self {
        Self(pfn << 12)
    }
}

impl VirtAddr {
    pub const fn new(a: usize) -> Self {
        Self(a)
    }
    pub const fn as_usize(self) -> usize {
        self.0
    }
    pub const fn add(self, off: usize) -> Self {
        Self(self.0 + off)
    }
    pub const fn as_ptr<T>(self) -> *const T {
        self.0 as *const T
    }
    pub const fn as_mut_ptr<T>(self) -> *mut T {
        self.0 as *mut T
    }
    pub const fn is_aligned(self, a: usize) -> bool {
        self.0 & (a - 1) == 0
    }
    pub const fn align_down(self, a: usize) -> Self {
        Self(self.0 & !(a - 1))
    }
    pub const fn align_up(self, a: usize) -> Self {
        Self((self.0 + a - 1) & !(a - 1))
    }
}

impl fmt::Debug for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PA({:#x})", self.0)
    }
}

impl fmt::Display for PhysAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

impl fmt::Debug for VirtAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VA({:#x})", self.0)
    }
}

impl fmt::Display for VirtAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}
