//! Configuration space: register offsets, the access trait (ECAM, or a fake in self-tests) and
//! the bounded capability walk.

use alloc::boxed::Box;

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;

use super::Address;

pub const VENDOR_ID: u16 = 0x00;
pub const COMMAND: u16 = 0x04;
pub const STATUS: u16 = 0x06;
pub const CLASS_REV: u16 = 0x08;
pub const HEADER_TYPE: u16 = 0x0e;
pub const BAR0: u16 = 0x10;
pub const SUBSYSTEM: u16 = 0x2c;
pub const CAP_PTR: u16 = 0x34;
pub const INTERRUPT: u16 = 0x3c;
/// Type 1 (bridge) header: primary/secondary/subordinate bus numbers + latency.
pub const BUS_NUMBERS: u16 = 0x18;
pub const IO_BASE: u16 = 0x1c;
pub const MEM_BASE: u16 = 0x20;
pub const PREF_BASE: u16 = 0x24;
pub const PREF_BASE_UPPER: u16 = 0x28;
pub const PREF_LIMIT_UPPER: u16 = 0x2c;
pub const IO_BASE_UPPER: u16 = 0x30;

pub const CMD_IO: u16 = 1 << 0;
pub const CMD_MEM: u16 = 1 << 1;
pub const CMD_BUS_MASTER: u16 = 1 << 2;
pub const CMD_INTX_DISABLE: u16 = 1 << 10;
pub const STATUS_CAP_LIST: u16 = 1 << 4;

pub mod cap {
    pub const MSI: u8 = 0x05;
    pub const VENDOR: u8 = 0x09;
    pub const PCIE: u8 = 0x10;
    pub const MSIX: u8 = 0x11;
}

/// Raw configuration space access (dword granular; `write16` for the command register, whose
/// neighbour is the write-1-to-clear status register). Absent functions read all-ones.
pub trait ConfigAccess: Sync {
    fn read32(&self, a: Address, off: u16) -> u32;
    fn write32(&self, a: Address, off: u16, v: u32);
    fn write16(&self, a: Address, off: u16, v: u16);

    fn read16(&self, a: Address, off: u16) -> u16 {
        (self.read32(a, off & !3) >> (8 * (off & 2))) as u16
    }

    fn read8(&self, a: Address, off: u16) -> u8 {
        (self.read32(a, off & !3) >> (8 * (off & 3))) as u8
    }
}

/// A generic ECAM window (`pci-host-ecam-generic`): 4 KiB of config space per function,
/// 1 MiB per bus, starting at the first bus of `bus-range`. Buses are mapped on first use
/// (a 256-bus window is 256 MiB of address space; a typical VM uses one or two buses).
pub struct Ecam {
    pa: u64,
    first_bus: u8,
    last_bus: u8,
    buses: Box<[Once<Option<MmioRegion>>]>,
}

impl Ecam {
    pub fn new(pa: u64, len: u64, first_bus: u8, last_bus: u8) -> Ecam {
        let fit = (len >> 20).clamp(1, 256) as usize - 1;
        let last = (first_bus as usize + fit).min(last_bus as usize) as u8;
        let n = (last - first_bus) as usize + 1;
        Ecam {
            pa,
            first_bus,
            last_bus: last,
            buses: (0..n).map(|_| Once::new()).collect(),
        }
    }

    pub fn bus_range(&self) -> (u8, u8) {
        (self.first_bus, self.last_bus)
    }

    fn function(&self, a: Address) -> Option<MmioRegion> {
        if a.bus < self.first_bus || a.bus > self.last_bus || a.dev >= 32 || a.func >= 8 {
            return None;
        }
        let i = (a.bus - self.first_bus) as usize;
        let bus = (*self.buses[i]
            .call_once(|| mm::ioremap((self.pa + ((i as u64) << 20)) as usize, 1 << 20).ok()))?;
        Some(bus.subregion(((a.dev as usize) << 15) | ((a.func as usize) << 12), 4096))
    }
}

impl ConfigAccess for Ecam {
    fn read32(&self, a: Address, off: u16) -> u32 {
        match self.function(a) {
            Some(r) if off < 4096 => r.read32(off as usize & !3),
            _ => u32::MAX,
        }
    }

    fn write32(&self, a: Address, off: u16, v: u32) {
        if let Some(r) = self.function(a)
            && off < 4096
        {
            r.write32(off as usize & !3, v);
        }
    }

    fn write16(&self, a: Address, off: u16, v: u16) {
        if let Some(r) = self.function(a)
            && off < 4096
        {
            r.write16(off as usize & !1, v);
        }
    }
}

/// Iterator over the standard capability list: `(id, offset)`. Hostile lists end the walk
/// instead of hanging it: pointers into the header, misaligned or out-of-range pointers, loops
/// (each dword is visited at most once) and lists longer than the 48 slots that fit.
pub struct CapIter<'a> {
    cfg: &'a dyn ConfigAccess,
    a: Address,
    next: u8,
    seen: [u64; 1],
    left: u8,
}

impl<'a> CapIter<'a> {
    pub fn new(cfg: &'a dyn ConfigAccess, a: Address) -> CapIter<'a> {
        let has = cfg.read16(a, STATUS) & STATUS_CAP_LIST != 0;
        CapIter {
            cfg,
            a,
            next: if has { cfg.read8(a, CAP_PTR) } else { 0 },
            seen: [0],
            left: 48,
        }
    }
}

impl Iterator for CapIter<'_> {
    type Item = (u8, u16);

    fn next(&mut self) -> Option<(u8, u16)> {
        let p = self.next & !3;
        if p < 0x40 || self.left == 0 {
            return None;
        }
        // 48 possible dwords (0x40..0x100): one bit each.
        let bit = 1u64 << ((p - 0x40) / 4);
        if self.seen[0] & bit != 0 {
            return None;
        }
        self.seen[0] |= bit;
        self.left -= 1;
        let v = self.cfg.read32(self.a, p as u16);
        self.next = (v >> 8) as u8;
        Some((v as u8, p as u16))
    }
}
