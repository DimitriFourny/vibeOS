//! Bus enumeration, BAR sizing and resource assignment.
//!
//! Policy: if the firmware left a complete, valid assignment (every bridge has bus numbers,
//! every memory BAR lies in a window of the host bridge) it is kept: UEFI has done this and a
//! GOP framebuffer handed over as `simple-framebuffer` may live in a BAR. Otherwise (direct
//! `-kernel` boot: everything is still at reset values) the whole tree is (re)numbered and
//! every BAR assigned here from the bridge windows by bump allocation, in one depth-first pass
//! so that each bridge's children get contiguous ranges for its forwarding windows. Decoding
//! is off while BARs are sized; endpoints end with memory, I/O and bus mastering off until a
//! driver claims them ([`super::PciDevice::enable`]).
//!
//! Everything read from config space is untrusted: bus numbers are visited once (no loops),
//! sizes come from the lowest set bit of the mask (any garbage yields a power of two), and a
//! BAR that does not fit stays unassigned (its device then refuses `enable`).

use alloc::vec::Vec;

use super::Address;
use super::config::{self as c, ConfigAccess};
use super::host::{Window, Windows};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    Io,
    Mem32,
    Mem64,
}

/// One base address register. `pci` is the bus address (what the BAR holds), `cpu` where the
/// CPU sees it; both are 0 while `assigned` is false.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub kind: BarKind,
    pub prefetch: bool,
    pub size: u64,
    pub pci: u64,
    pub cpu: u64,
    pub assigned: bool,
}

/// One function found by the scan.
#[derive(Clone, Debug)]
pub struct Function {
    pub address: Address,
    pub vendor: u16,
    pub device: u16,
    /// `class << 16 | subclass << 8 | prog_if`.
    pub class: u32,
    pub revision: u8,
    pub subsys_vendor: u16,
    pub subsys_device: u16,
    /// Header layout: 0 endpoint, 1 PCI-PCI bridge, 2 CardBus bridge.
    pub header: u8,
    pub bars: [Option<Bar>; 6],
    /// Interrupt pin (1 = INTA .. 4 = INTD, 0 = none).
    pub pin: u8,
    /// Index (in the scan result) of the bridge this function sits behind.
    pub parent: Option<usize>,
}

/// Bump allocator over one window (bus addresses).
#[derive(Clone, Copy, Debug)]
pub struct Bump {
    pub win: Window,
    pub next: u64,
}

impl Bump {
    pub fn new(win: Window) -> Bump {
        Bump { win, next: win.pci }
    }

    /// `size` bytes aligned to `align` (powers of two), or `None` when the window is full.
    pub fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let a = self.next.checked_add(align - 1)? & !(align - 1);
        let end = a.checked_add(size)?;
        if a < self.win.pci || end > self.win.pci + self.win.size {
            return None;
        }
        self.next = end;
        Some(a)
    }

    fn align(&mut self, align: u64) {
        let a = self.next.saturating_add(align - 1) & !(align - 1);
        self.next = a.min(self.win.pci + self.win.size);
    }
}

pub struct Scan<'a> {
    cfg: &'a dyn ConfigAccess,
    win: Windows,
    assign: bool,
    io: Option<Bump>,
    mem32: Option<Bump>,
    mem64: Option<Bump>,
    pub funcs: Vec<Function>,
    visited: [u64; 4],
    first_bus: u8,
    last_bus: u8,
    next_bus: u16,
    /// Bridges between the root bus and the bus being scanned.
    depth: u8,
    /// Keep mode: everything the firmware left is usable.
    pub valid: bool,
}

/// Enumerates the hierarchy below a host bridge, keeping or (re)assigning resources (see the
/// module comment). Returns the functions and whether the assignment was the firmware's.
pub fn enumerate(
    cfg: &dyn ConfigAccess,
    win: Windows,
    first_bus: u8,
    last_bus: u8,
) -> (Vec<Function>, bool) {
    let mut s = Scan::new(cfg, win, first_bus, last_bus, false);
    s.bus(first_bus, None, true);
    if s.valid && !s.funcs.is_empty() {
        return (s.funcs, true);
    }
    let mut s = Scan::new(cfg, win, first_bus, last_bus, true);
    s.bus(first_bus, None, true);
    (s.funcs, false)
}

/// Bridge nesting followed (the scan recurses per level; real hierarchies are a few deep).
pub const MAX_DEPTH: u8 = 12;

impl<'a> Scan<'a> {
    pub fn new(
        cfg: &'a dyn ConfigAccess,
        win: Windows,
        first_bus: u8,
        last_bus: u8,
        assign: bool,
    ) -> Scan<'a> {
        // I/O port 0 and the legacy ISA range are best left alone.
        let io = win.io.map(|w| {
            let mut b = Bump::new(w);
            b.next = b.next.max(0x1000);
            b
        });
        Scan {
            cfg,
            win,
            assign,
            io,
            mem32: win.mem32.map(Bump::new),
            mem64: win.mem64.map(Bump::new),
            funcs: Vec::new(),
            visited: [0; 4],
            first_bus,
            last_bus,
            next_bus: first_bus as u16 + 1,
            depth: 0,
            valid: true,
        }
    }

    fn present(&self, a: Address) -> Option<u32> {
        let id = self.cfg.read32(a, c::VENDOR_ID);
        let vendor = id as u16;
        (vendor != 0xffff && vendor != 0).then_some(id)
    }

    /// Scans `bus` (behind bridge `parent`); `mem64_ok`: 64-bit BARs may go above 4 GiB.
    pub fn bus(&mut self, bus: u8, parent: Option<usize>, mem64_ok: bool) {
        let (w, b) = (bus as usize / 64, 1u64 << (bus % 64));
        if self.visited[w] & b != 0 {
            return;
        }
        self.visited[w] |= b;
        let start = self.funcs.len();
        for dev in 0..32 {
            if !self.valid {
                return; // keep mode already failed: the assign pass redoes everything
            }
            // Config accesses are VM exits (several us each under HVF): none are repeated.
            let a0 = Address { bus, dev, func: 0 };
            let Some(id) = self.present(a0) else {
                continue;
            };
            let hdr = self.cfg.read8(a0, c::HEADER_TYPE);
            self.add(a0, id, hdr, parent);
            // Only function 0's multi-function bit counts.
            if hdr & 0x80 != 0 {
                for func in 1..8 {
                    let a = Address { bus, dev, func };
                    if let Some(id) = self.present(a) {
                        let hdr = self.cfg.read8(a, c::HEADER_TYPE);
                        self.add(a, id, hdr, parent);
                    }
                }
            }
        }
        let end = self.funcs.len();
        if self.assign {
            // Stale bus numbers on a sibling bridge would steal config cycles meant for the
            // buses we hand out below.
            for i in start..end {
                if self.funcs[i].header == 1 {
                    let a = self.funcs[i].address;
                    let lat = self.cfg.read32(a, c::BUS_NUMBERS) & 0xff00_0000;
                    self.cfg.write32(a, c::BUS_NUMBERS, lat | bus as u32);
                }
            }
        }
        for i in start..end {
            self.resources(i, parent.is_none(), mem64_ok);
            if self.funcs[i].header == 1 {
                self.bridge(i, mem64_ok);
            }
        }
    }

    fn add(&mut self, a: Address, id: u32, hdr: u8, parent: Option<usize>) {
        let cr = self.cfg.read32(a, c::CLASS_REV);
        let header = hdr & 0x7f;
        let sub = if header == 0 {
            self.cfg.read32(a, c::SUBSYSTEM)
        } else {
            0
        };
        self.funcs.push(Function {
            address: a,
            vendor: id as u16,
            device: (id >> 16) as u16,
            class: cr >> 8,
            revision: cr as u8,
            subsys_vendor: sub as u16,
            subsys_device: (sub >> 16) as u16,
            header,
            bars: [None; 6],
            pin: self.cfg.read8(a, c::INTERRUPT + 1).min(4),
            parent,
        });
    }

    /// Sizes the BARs of function `i` and keeps/assigns them. On the root bus any 64-bit BAR
    /// may go to the 64-bit window; behind bridges only prefetchable ones (through the
    /// bridge's 64-bit prefetchable window, if it has one: `mem64_ok`).
    fn resources(&mut self, i: usize, root: bool, mem64_ok: bool) {
        let (a, header) = (self.funcs[i].address, self.funcs[i].header);
        let n = match header {
            0 => 6,
            1 => 2,
            _ => 0,
        };
        let cmd = self.cfg.read16(a, c::COMMAND);
        let decode = c::CMD_IO | c::CMD_MEM | c::CMD_BUS_MASTER;
        if cmd & decode != 0 {
            self.cfg.write16(a, c::COMMAND, cmd & !decode);
        }
        let mut idx = 0;
        while idx < n && (self.assign || self.valid) {
            let slot = idx;
            let bar = self.size_bar(a, &mut idx, n);
            if let Some(mut b) = bar {
                let hi = b.kind == BarKind::Mem64 && (root || (mem64_ok && b.prefetch));
                self.place(a, slot, &mut b, hi);
                self.funcs[i].bars[slot] = Some(b);
            }
        }
        // Keep mode: decoding as the firmware left it (a firmware framebuffer may be live),
        // but no bus mastering until a driver asks; bridges keep forwarding.
        let keep = if header == 1 {
            cmd
        } else {
            cmd & !c::CMD_BUS_MASTER
        };
        self.cfg
            .write16(a, c::COMMAND, if self.assign { 0 } else { keep });
    }

    /// Sizes the BAR at `*idx` (advancing past both halves of a 64-bit one). The original
    /// value is written back unless assign mode is about to overwrite it anyway.
    fn size_bar(&self, a: Address, idx: &mut usize, n: usize) -> Option<Bar> {
        let off = c::BAR0 + 4 * *idx as u16;
        *idx += 1;
        let probe = |off: u16| {
            let orig = self.cfg.read32(a, off);
            self.cfg.write32(a, off, u32::MAX);
            (orig, self.cfg.read32(a, off))
        };
        let restore = |off: u16, (orig, m): (u32, u32)| {
            if m != orig {
                self.cfg.write32(a, off, orig);
            }
        };
        let lo = probe(off);
        let (orig, m) = lo;
        let mut hi = None;
        let bar = if orig & 1 != 0 {
            Some((BarKind::Io, false, (m & !3) as u64, (orig & !3) as u64))
        } else {
            match (orig >> 1) & 3 {
                0 | 1 => Some((
                    BarKind::Mem32,
                    orig & 8 != 0,
                    (m & !0xf) as u64,
                    (orig & !0xf) as u64,
                )),
                // A 64-bit BAR in the last slot has no upper half.
                2 if *idx < n => {
                    *idx += 1;
                    let (horig, hm) = probe(off + 4);
                    hi = Some((horig, hm));
                    Some((
                        BarKind::Mem64,
                        orig & 8 != 0,
                        (hm as u64) << 32 | (m & !0xf) as u64,
                        (horig as u64) << 32 | (orig & !0xf) as u64,
                    ))
                }
                _ => None,
            }
        };
        let bar = bar
            .filter(|b| b.2 != 0)
            .map(|(kind, prefetch, mask, pci)| Bar {
                kind,
                prefetch,
                size: mask.isolate_lowest_one(),
                pci,
                cpu: 0,
                assigned: false,
            });
        if bar.is_none() || !self.assign {
            restore(off, lo);
            if let Some(h) = hi {
                restore(off + 4, h);
            }
        }
        bar
    }

    /// Validates (keep mode) or allocates (assign mode) BAR `slot`, then translates it.
    fn place(&mut self, a: Address, slot: usize, b: &mut Bar, high: bool) {
        if self.assign {
            let pick = match b.kind {
                BarKind::Io => self.io.as_mut(),
                BarKind::Mem64 if high && self.mem64.is_some() => self.mem64.as_mut(),
                BarKind::Mem32 | BarKind::Mem64 => self.mem32.as_mut(),
            };
            let addr = pick.and_then(|w| w.alloc(b.size, b.size.max(16)));
            let v = addr.unwrap_or(0);
            let off = c::BAR0 + 4 * slot as u16;
            // The low bits are read-only type flags: what is written there does not matter.
            let flags = match b.kind {
                BarKind::Io => 1,
                BarKind::Mem32 => (b.prefetch as u32) << 3,
                BarKind::Mem64 => 4 | (b.prefetch as u32) << 3,
            };
            self.cfg.write32(a, off, v as u32 | flags);
            if b.kind == BarKind::Mem64 {
                self.cfg.write32(a, off + 4, (v >> 32) as u32);
            }
            b.pci = v;
            b.assigned = addr.is_some();
        } else {
            b.assigned = b.pci != 0;
        }
        let win = match b.kind {
            BarKind::Io => self.win.io,
            _ => [self.win.mem32, self.win.mem64]
                .into_iter()
                .flatten()
                .find(|w| w.contains(b.pci, b.size)),
        };
        match win.filter(|w| b.assigned && w.contains(b.pci, b.size)) {
            Some(w) => b.cpu = b.pci - w.pci + w.cpu,
            None => {
                if b.kind != BarKind::Io {
                    // An I/O BAR the firmware skipped is no reason to start over: nothing
                    // here uses port I/O.
                    self.valid = false;
                }
                b.assigned = false;
                b.pci = 0;
                b.cpu = 0;
            }
        }
    }

    /// Recurses below bridge `i` (keep mode: its firmware bus numbers; assign mode: new ones,
    /// plus forwarding windows sized to what the children got).
    fn bridge(&mut self, i: usize, mem64_ok: bool) {
        if self.depth >= MAX_DEPTH {
            return; // the subtree stays unreachable (assign mode) / unscanned (keep mode)
        }
        self.depth += 1;
        self.bridge_inner(i, mem64_ok);
        self.depth -= 1;
    }

    fn bridge_inner(&mut self, i: usize, mem64_ok: bool) {
        let a = self.funcs[i].address;
        let nums = self.cfg.read32(a, c::BUS_NUMBERS);
        if !self.assign {
            let (sec, sub) = ((nums >> 8) as u8, (nums >> 16) as u8);
            if sec <= a.bus || sub < sec || sec < self.first_bus || sub > self.last_bus {
                self.valid = false;
                return;
            }
            self.bus(sec, Some(i), mem64_ok);
            return;
        }
        if self.next_bus > self.last_bus as u16 {
            return; // out of bus numbers: the subtree stays unreachable
        }
        let sec = self.next_bus as u8;
        self.next_bus += 1;
        let lat = nums & 0xff00_0000;
        let hdr = |sub: u8| lat | (sub as u32) << 16 | (sec as u32) << 8 | a.bus as u32;
        self.cfg.write32(a, c::BUS_NUMBERS, hdr(self.last_bus));
        // A 64-bit prefetchable window (low nibble 1) is needed to forward 64-bit BARs.
        let pref64 = self.cfg.read16(a, c::PREF_BASE) & 0xf == 1;
        const MB: u64 = 1 << 20;
        let starts = [
            (&mut self.io, 4096),
            (&mut self.mem32, MB),
            (&mut self.mem64, MB),
        ]
        .map(|(w, align)| {
            w.as_mut().map(|w| {
                w.align(align);
                w.next
            })
        });
        self.bus(sec, Some(i), mem64_ok && pref64);
        let sub = (self.next_bus - 1) as u8;
        self.cfg.write32(a, c::BUS_NUMBERS, hdr(sub));
        let span = |w: &mut Option<Bump>, s: Option<u64>, align: u64| {
            let w = w.as_mut()?;
            w.align(align);
            let s = s?;
            (w.next > s).then_some((s, w.next - 1))
        };
        match span(&mut self.io, starts[0], 4096) {
            Some((s, e)) => {
                self.cfg.write16(
                    a,
                    c::IO_BASE,
                    ((s >> 8) & 0xf0) as u16 | (((e >> 8) & 0xf0) as u16) << 8,
                );
                self.cfg.write32(
                    a,
                    c::IO_BASE_UPPER,
                    (s >> 16) as u32 & 0xffff | ((e >> 16) as u32) << 16,
                );
            }
            None => self.cfg.write16(a, c::IO_BASE, 0x00f0),
        }
        let window =
            |s: u64, e: u64| ((s >> 16) & 0xfff0) as u32 | (((e >> 16) & 0xfff0) as u32) << 16;
        match span(&mut self.mem32, starts[1], MB) {
            Some((s, e)) => self.cfg.write32(a, c::MEM_BASE, window(s, e)),
            None => self.cfg.write32(a, c::MEM_BASE, 0x0000_fff0),
        }
        match span(&mut self.mem64, starts[2], MB).filter(|_| pref64) {
            Some((s, e)) => {
                self.cfg.write32(a, c::PREF_BASE, window(s, e));
                self.cfg.write32(a, c::PREF_BASE_UPPER, (s >> 32) as u32);
                self.cfg.write32(a, c::PREF_LIMIT_UPPER, (e >> 32) as u32);
            }
            None => {
                self.cfg.write32(a, c::PREF_BASE, 0x0000_fff0);
                self.cfg.write32(a, c::PREF_BASE_UPPER, 0);
                self.cfg.write32(a, c::PREF_LIMIT_UPPER, 0);
            }
        }
    }
}
