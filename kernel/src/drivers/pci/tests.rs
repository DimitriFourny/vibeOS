//! PCI self-tests against a fake configuration space (enumeration, BAR sizing and assignment,
//! hostile contents) and the device-tree decoding (`ranges`, `interrupt-map`).

use alloc::vec;
use alloc::vec::Vec;

use super::config::{self as c, CapIter, ConfigAccess};
use super::host::{self, IntxMap, Window, Windows};
use super::scan::{self, BarKind, Bump};
use super::{Address, Class, Ids, PciDevice, route_intx};
use crate::dtb::{IrqSpec, Trigger};
use crate::ktest;
use crate::sync::{Once, SpinLock};

/// One fake function: registers plus a read-only bit mask per dword (BAR sizes are the
/// writable bits of the BAR).
struct FakeFn {
    /// Bridge (index) whose secondary bus this function sits on; `None`: bus 0.
    parent: Option<usize>,
    dev: u8,
    func: u8,
    /// Hostile: answers on every bus.
    everywhere: bool,
    regs: [u32; 64],
    ro: [u32; 64],
}

struct Fake {
    fns: SpinLock<Vec<FakeFn>>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            fns: SpinLock::new(Vec::new()),
        }
    }

    /// Adds a function; `class` is `class << 16 | sub << 8 | prog_if`, `header` the header
    /// type byte (bit 7 = multi-function).
    fn add(
        &self,
        parent: Option<usize>,
        dev: u8,
        func: u8,
        id: u32,
        class: u32,
        header: u8,
    ) -> usize {
        let mut f = FakeFn {
            parent,
            dev,
            func,
            everywhere: false,
            regs: [0; 64],
            ro: [0; 64],
        };
        f.regs[0] = id;
        f.ro[0] = !0;
        f.regs[2] = class << 8 | 1;
        f.ro[2] = !0;
        f.regs[3] = (header as u32) << 16;
        f.ro[3] = !0;
        // Unimplemented BARs read 0 whatever is written.
        let nbars = if header & 0x7f == 1 { 2 } else { 6 };
        f.ro[4..4 + nbars].fill(!0);
        if header & 0x7f == 1 {
            // Bridge: 64-bit prefetchable window and 32-bit I/O window capability bits.
            f.regs[9] = 0x0001_0001;
            f.ro[9] = 0x000f_000f;
            f.regs[7] = 0x0101;
            f.ro[7] = 0x0f0f;
        }
        let mut fns = self.fns.lock();
        fns.push(f);
        fns.len() - 1
    }

    /// Declares BAR `n`: `flags` (low bits: I/O, 64-bit, prefetchable), `size` (power of two;
    /// for 64-bit BARs up to 2^63).
    fn bar(&self, i: usize, n: usize, flags: u32, size: u64) {
        let mut fns = self.fns.lock();
        let f = &mut fns[i];
        let mask = !(size - 1);
        let low = if flags & 1 != 0 { 3 } else { 0xf };
        f.regs[4 + n] = flags;
        f.ro[4 + n] = !(mask as u32) | low;
        if flags & 7 == 4 {
            f.ro[5 + n] = !((mask >> 32) as u32);
        }
    }

    /// Raw register poke (`ro` bits included).
    fn set(&self, i: usize, off: usize, v: u32, ro: u32) {
        let mut fns = self.fns.lock();
        fns[i].regs[off / 4] = v;
        fns[i].ro[off / 4] = ro;
    }

    fn get(&self, i: usize, off: usize) -> u32 {
        self.fns.lock()[i].regs[off / 4]
    }

    fn bus_of(fns: &[FakeFn], i: usize, hops: usize) -> Option<u8> {
        match fns[i].parent {
            None => Some(0),
            Some(_) if hops > 64 => None,
            Some(p) => {
                Self::bus_of(fns, p, hops + 1)?;
                let sec = (fns[p].regs[6] >> 8) as u8;
                (sec != 0).then_some(sec)
            }
        }
    }

    fn find(&self, a: Address) -> Option<usize> {
        let fns = self.fns.lock();
        (0..fns.len()).find(|&i| {
            fns[i].dev == a.dev
                && fns[i].func == a.func
                && (fns[i].everywhere || Self::bus_of(&fns, i, 0) == Some(a.bus))
        })
    }
}

impl ConfigAccess for Fake {
    fn read32(&self, a: Address, off: u16) -> u32 {
        match self.find(a) {
            Some(i) if off < 256 => self.fns.lock()[i].regs[off as usize / 4],
            _ => u32::MAX,
        }
    }

    fn write32(&self, a: Address, off: u16, v: u32) {
        if let Some(i) = self.find(a)
            && off < 256
        {
            let mut fns = self.fns.lock();
            let f = &mut fns[i];
            let k = off as usize / 4;
            f.regs[k] = (v & !f.ro[k]) | (f.regs[k] & f.ro[k]);
        }
    }

    fn write16(&self, a: Address, off: u16, v: u16) {
        let sh = 8 * (off & 2);
        let old = self.read32(a, off & !3);
        // A real 16-bit write leaves the other half alone (no write-1-to-clear side effects).
        let merged = (old & !(0xffff << sh)) | (v as u32) << sh;
        self.write32(a, off & !3, merged);
    }
}

fn windows() -> Windows {
    Windows {
        io: Some(Window {
            cpu: 0x3eff_0000,
            pci: 0,
            size: 0x1_0000,
        }),
        mem32: Some(Window {
            cpu: 0x1000_0000,
            pci: 0x1000_0000,
            size: 0x2eff_0000,
        }),
        mem64: Some(Window {
            cpu: 0x80_0000_0000,
            pci: 0x80_0000_0000,
            size: 0x80_0000_0000,
        }),
    }
}

const MEM32: u32 = 0;
const MEM64_PREF: u32 = 0xc;
const IO: u32 = 1;

/// Host bridge, an endpoint with three kinds of BARs, a multi-function device, a bridge with
/// a device behind it.
fn sample() -> (Fake, [usize; 5]) {
    let f = Fake::new();
    f.add(None, 0, 0, 0x0008_1b36, 0x06_00_00, 0);
    let ep = f.add(None, 1, 0, 0x1041_1af4, 0x02_00_00, 0);
    f.bar(ep, 0, MEM32, 0x1000);
    f.bar(ep, 1, IO, 0x20);
    f.bar(ep, 2, MEM64_PREF, 0x4000);
    f.set(ep, 0x3c, 0x0100, 0xff00); // INTA
    f.add(None, 2, 0, 0x1042_1af4, 0x01_00_00, 0x80);
    let mf3 = f.add(None, 2, 3, 0x1044_1af4, 0x00_ff_00, 0);
    f.bar(mf3, 0, MEM32, 0x10_0000);
    let br = f.add(None, 3, 0, 0x000c_1b36, 0x06_04_00, 1);
    let child = f.add(Some(br), 0, 0, 0x1045_1af4, 0x00_ff_00, 0);
    f.bar(child, 4, MEM64_PREF, 0x1_0000);
    f.bar(child, 1, MEM32, 0x1000);
    f.set(child, 0x3c, 0x0200, 0xff00); // INTB
    (f, [ep, mf3, br, child, 0])
}

fn bars_ok(funcs: &[scan::Function], w: &Windows) {
    let mut seen: Vec<(u64, u64)> = Vec::new();
    for f in funcs {
        for b in f.bars.iter().flatten() {
            assert!(b.assigned, "{} unassigned BAR", f.address);
            assert_eq!(b.pci % b.size, 0, "misaligned BAR");
            let win = match b.kind {
                BarKind::Io => w.io.unwrap(),
                BarKind::Mem32 => w.mem32.unwrap(),
                BarKind::Mem64 => w.mem64.unwrap(),
            };
            assert!(win.contains(b.pci, b.size), "BAR outside its window");
            assert_eq!(b.cpu, b.pci - win.pci + win.cpu);
            if b.kind != BarKind::Io {
                assert!(
                    seen.iter().all(|&(s, e)| b.pci + b.size <= s || b.pci >= e),
                    "overlapping BARs"
                );
                seen.push((b.pci, b.pci + b.size));
            }
        }
    }
}

ktest!(
    fn pci_enumerate_assign_then_keep() {
        let (f, [ep, mf3, br, child, _]) = sample();
        let w = windows();
        let (funcs, firmware) = scan::enumerate(&f, w, 0, 255);
        assert!(!firmware, "reset values are not a firmware assignment");
        let addrs: Vec<(u8, u8, u8)> = funcs
            .iter()
            .map(|f| (f.address.bus, f.address.dev, f.address.func))
            .collect();
        assert_eq!(
            addrs,
            vec![
                (0, 0, 0),
                (0, 1, 0),
                (0, 2, 0),
                (0, 2, 3),
                (0, 3, 0),
                (1, 0, 0)
            ]
        );
        assert_eq!(funcs[5].parent, Some(4));
        assert_eq!(funcs[1].pin, 1);
        bars_ok(&funcs, &w);
        let e = &funcs[1].bars;
        assert_eq!(
            e[0].map(|b| (b.kind, b.size)),
            Some((BarKind::Mem32, 0x1000))
        );
        assert_eq!(e[1].map(|b| (b.kind, b.size)), Some((BarKind::Io, 0x20)));
        assert_eq!(
            e[2].map(|b| (b.kind, b.prefetch, b.size)),
            Some((BarKind::Mem64, true, 0x4000))
        );
        assert!(e[3].is_none(), "upper half of a 64-bit BAR");
        assert!(
            e[1].unwrap().pci >= 0x1000,
            "I/O allocation starts above the ISA range"
        );
        // The registers hold what the scan reports, decoding is off.
        assert_eq!(f.get(ep, 0x10), e[0].unwrap().pci as u32);
        assert_eq!(f.get(ep, 0x1c), (e[2].unwrap().pci >> 32) as u32);
        assert_eq!(f.get(ep, 0x04) & 7, 0);
        assert_eq!(f.get(mf3, 0x10), funcs[3].bars[0].unwrap().pci as u32);
        // Bridge: buses 0 -> 1..1, windows around the child's BARs.
        assert_eq!(f.get(br, 0x18) & 0xff_ffff, 0x01_01_00);
        let cb = funcs[5].bars;
        let (m32, m64) = (cb[1].unwrap(), cb[4].unwrap());
        let mem = f.get(br, 0x20);
        let (mb, ml) = (
            ((mem & 0xfff0) as u64) << 16,
            ((mem >> 16 & 0xfff0) as u64) << 16 | 0xf_ffff,
        );
        assert!(mb <= m32.pci && m32.pci + m32.size - 1 <= ml, "mem window");
        let pref = f.get(br, 0x24);
        let pb = ((pref & 0xfff0) as u64) << 16 | (f.get(br, 0x28) as u64) << 32;
        let pl = ((pref >> 16 & 0xfff0) as u64) << 16 | (f.get(br, 0x2c) as u64) << 32 | 0xf_ffff;
        assert!(
            pb <= m64.pci && m64.pci + m64.size - 1 <= pl,
            "prefetchable window"
        );
        assert_eq!(
            f.get(br, 0x1c) & 0xffff,
            0x01f1,
            "no I/O behind: window closed"
        );
        // Second boot over the same state: the assignment is kept as is.
        let (again, firmware) = scan::enumerate(&f, w, 0, 255);
        assert!(firmware, "a complete assignment is kept");
        for (a, b) in funcs.iter().zip(&again) {
            assert_eq!(a.bars, b.bars);
        }
        // One BAR lost: everything is redone (consistently).
        let ro = f.fns.lock()[child].ro[5];
        f.set(child, 0x10 + 4, 0, ro);
        let (redo, firmware) = scan::enumerate(&f, w, 0, 255);
        assert!(!firmware);
        bars_ok(&redo, &w);
        assert_eq!(redo.len(), 6);
    }
);

ktest!(
    fn pci_hostile_config_space() {
        let f = Fake::new();
        // Function 0 without the multi-function bit: its siblings do not exist.
        f.add(None, 0, 0, 0x1111_1af4, 0, 0);
        f.add(None, 0, 5, 0x2222_1af4, 0, 0);
        // No function 0: no device, whatever the other functions say.
        f.add(None, 1, 1, 0x3333_1af4, 0, 0x80);
        // Absurd and broken BARs.
        let bad = f.add(None, 2, 0, 0x4444_1af4, 0, 0);
        f.bar(bad, 0, MEM32, 0x8000_0000); // 2 GiB: does not fit the 32-bit window
        f.bar(bad, 2, MEM64_PREF, 1 << 63); // 8 EiB
        f.set(bad, 0x10 + 4 * 5, 4, 0xf); // 64-bit BAR in the last slot: no upper half
        // Garbage mask: the size is its lowest set bit.
        let odd = f.add(None, 3, 0, 0x5555_1af4, 0, 0);
        f.set(odd, 0x10, 0, 0xf0f0_f0ff);
        // A bridge that answers on every bus: new bus after new bus.
        let evil = f.add(None, 4, 0, 0x6666_1af4, 0x06_04_00, 0x81);
        f.fns.lock()[evil].everywhere = true;
        // A bridge whose bus numbers do not stick.
        let stuck = f.add(None, 5, 0, 0x7777_1af4, 0x06_04_00, 1);
        f.set(stuck, 0x18, 0, !0);
        f.add(Some(stuck), 0, 0, 0x8888_1af4, 0, 0);
        let (funcs, firmware) = scan::enumerate(&f, windows(), 0, 255);
        assert!(!firmware);
        let ids: Vec<u16> = funcs
            .iter()
            .filter(|x| x.address.bus == 0)
            .map(|x| x.device)
            .collect();
        assert_eq!(ids, vec![0x1111, 0x4444, 0x5555, 0x6666, 0x7777]);
        assert!(
            !funcs.iter().any(|x| x.device == 0x8888),
            "unreachable device found"
        );
        let b = &funcs[1].bars;
        assert!(b[0].is_some_and(|b| !b.assigned && b.size == 0x8000_0000));
        assert!(b[2].is_some_and(|b| !b.assigned && b.size == 1 << 63));
        assert!(b[5].is_none());
        assert_eq!(f.get(bad, 0x10), 0, "an unplaceable BAR is parked at 0");
        assert_eq!(funcs[2].bars[0].map(|b| b.size), Some(0x100));
        // The everywhere-bridge recursion is bounded by the nesting limit.
        let depth = |mut i: usize| {
            let mut n = 0;
            while let Some(p) = funcs[i].parent {
                (i, n) = (p, n + 1);
            }
            n
        };
        let deepest = (0..funcs.len()).map(depth).max().unwrap();
        assert!(deepest <= scan::MAX_DEPTH, "nesting {}", deepest);
        // Bounded bus range: a window of 2 buses stops numbering at bus 1.
        let (funcs, _) = scan::enumerate(&f, windows(), 0, 1);
        assert!(funcs.iter().all(|x| x.address.bus <= 1));
    }
);

ktest!(
    fn pci_capability_walk() {
        let f = Fake::new();
        let i = f.add(None, 0, 0, 0x1000_1af4, 0, 0);
        let a = Address {
            bus: 0,
            dev: 0,
            func: 0,
        };
        let caps = |f: &Fake| CapIter::new(f, a).collect::<Vec<_>>();
        f.set(i, 0x34, 0x40, !0);
        assert!(
            caps(&f).is_empty(),
            "no capability list without the status bit"
        );
        f.set(i, 0x04, (c::STATUS_CAP_LIST as u32) << 16, 0);
        // 0x40 -> 0x50 -> 0x41 (= 0x40 with reserved bits): a loop.
        f.set(i, 0x40, 0x5011, 0);
        f.set(i, 0x50, 0x4109, 0);
        assert_eq!(caps(&f), vec![(0x11, 0x40), (0x09, 0x50)]);
        // Pointer into the header.
        f.set(i, 0x50, 0x2009, 0);
        assert_eq!(caps(&f).len(), 2);
        // The longest possible chain: every dword, then back to the start.
        for k in 0..48u32 {
            let off = 0x40 + 4 * k;
            let next = if k == 47 { 0x40 } else { off + 4 };
            f.set(i, off as usize, next << 8 | 0x09, 0);
        }
        assert_eq!(caps(&f).len(), 48);
        // Out of range pointer (reserved bits masked), end of list.
        f.set(i, 0xfc, 0x0009, 0);
        f.set(i, 0x34, 0xfe, !0);
        assert_eq!(caps(&f), vec![(0x09, 0xfc)]);
    }
);

ktest!(
    fn pci_bump_allocator() {
        let mut b = Bump::new(Window {
            cpu: 0x1000_0000,
            pci: 0x1000_0000,
            size: 0x10_0000,
        });
        assert_eq!(b.alloc(0x1000, 0x1000), Some(0x1000_0000));
        assert_eq!(b.alloc(0x10, 0x10), Some(0x1000_1000));
        assert_eq!(b.alloc(0x4000, 0x4000), Some(0x1000_4000), "aligned up");
        assert_eq!(
            b.alloc(0x10_0000, 0x10_0000),
            None,
            "too big for what is left"
        );
        assert_eq!(b.alloc(0x8_0000, 0x8_0000), Some(0x1008_0000));
        assert_eq!(b.alloc(0x10, 0x10), None, "full");
        let mut top = Bump::new(Window {
            cpu: 0,
            pci: u64::MAX - 0x1fff,
            size: 0x1000,
        });
        assert_eq!(top.alloc(0x1000, 1 << 63), None, "overflow while aligning");
        assert_eq!(top.alloc(u64::MAX, 1), None, "overflow of the end");
        assert_eq!(top.alloc(0x1000, 0x1000), Some(u64::MAX - 0x1fff));
    }
);

/// QEMU `virt`'s `interrupt-map` (4 slots x 4 pins onto SPIs 3..6, parent GIC with 2 address
/// cells) and `ranges`, as QEMU 11 generates them.
const QEMU_MAP: [u32; 160] = {
    let mut m = [0u32; 160];
    let mut i = 0;
    while i < 16 {
        let (dev, pin) = ((i / 4) as u32, (i % 4) as u32 + 1);
        let row = [
            dev << 11,
            0,
            0,
            pin,
            0x8002,
            0,
            0,
            0,
            (dev + pin - 1) % 4 + 3,
            4,
        ];
        let mut k = 0;
        while k < 10 {
            m[10 * i + k] = row[k];
            k += 1;
        }
        i += 1;
    }
    m
};

fn qemu_map() -> IntxMap {
    host::parse_intx_map(&QEMU_MAP, &[0x1800, 0, 0, 7], |ph| {
        (ph == 0x8002).then_some((2, 3))
    })
}

fn spi(n: u32) -> IrqSpec {
    IrqSpec {
        intid: 32 + n,
        trigger: Trigger::Level,
    }
}

ktest!(
    fn pci_interrupt_map_lookup() {
        let m = qemu_map();
        assert_eq!(m.entries.len(), 16);
        let bdf = |dev: u16| dev << 3;
        assert_eq!(m.lookup(bdf(0), 1), Some(spi(3)));
        assert_eq!(m.lookup(bdf(1), 1), Some(spi(4)));
        assert_eq!(m.lookup(bdf(3), 2), Some(spi(3)));
        // The mask keeps the slot's low 2 bits: slot 5 routes like slot 1; the function and
        // bus numbers do not matter.
        assert_eq!(m.lookup(bdf(5), 1), Some(spi(4)));
        assert_eq!(m.lookup(bdf(1) | 0x107, 1), Some(spi(4)));
        assert_eq!(m.lookup(bdf(0), 0), None, "no pin");
        assert_eq!(m.lookup(bdf(0), 5), None, "pin 5: no row");
        // Unknown parent or truncated map: rows dropped, no panic.
        assert!(
            host::parse_intx_map(&QEMU_MAP, &[0x1800, 0, 0, 7], |_| None)
                .entries
                .is_empty()
        );
        assert_eq!(
            host::parse_intx_map(&QEMU_MAP[..27], &[], |_| Some((2, 3)))
                .entries
                .len(),
            2
        );
        assert!(
            host::parse_intx_map(&QEMU_MAP, &[], |_| Some((9, 3)))
                .entries
                .is_empty()
        );
    }
);

fn fake_device(address: Address, parent: Option<usize>) -> PciDevice {
    PciDevice {
        address,
        ids: Ids {
            vendor: 0,
            device: 0,
            subsys_vendor: 0,
            subsys_device: 0,
            revision: 0,
        },
        class: Class(0),
        header: 0,
        bars: [None; 6],
        host: 0,
        parent,
        intx: None,
        claimed: Once::new(),
        msix_cap: Once::new(),
    }
}

ktest!(
    fn pci_intx_swizzle_through_bridges() {
        let m = qemu_map();
        let at = |bus, dev| Address { bus, dev, func: 0 };
        // Root port at 00:04 (slot 0 of the map after masking), a switch port at 01:00, an
        // endpoint at 02:03 using INTB.
        let devs = vec![
            fake_device(at(0, 4), None),
            fake_device(at(1, 0), Some(0)),
            fake_device(at(2, 3), Some(1)),
        ];
        // INTB at slot 3 -> INTA (2-1+3 = 4 -> pin 1)... then slot 0 on bus 1 (no change),
        // then the root port's slot 4 (masked to 0) with pin 1: SPI 3.
        assert_eq!(route_intx(&devs, 2, 2, &m), Some(spi(3)));
        assert_eq!(route_intx(&devs, 2, 1, &m), m.lookup(4 << 3, 4));
        assert_eq!(route_intx(&devs, 0, 3, &m), Some(spi(5)));
        assert_eq!(route_intx(&devs, 2, 0, &m), None);
    }
);

ktest!(
    fn pci_ranges_windows() {
        // QEMU virt: I/O 64 KiB at 0x3eff0000, 32-bit memory, 64-bit memory at 512 GiB.
        let r = [
            0x0100_0000,
            0,
            0,
            0,
            0x3eff_0000,
            0,
            0x1_0000, //
            0x0200_0000,
            0,
            0x1000_0000,
            0,
            0x1000_0000,
            0,
            0x2eff_0000, //
            0x0300_0000,
            0x80,
            0,
            0x80,
            0,
            0x80,
            0, //
            0x4300_0000,
            0,
            0,
            0,
            0,
            0,
            0x10, // smaller prefetchable 64-bit window: ignored
            0x0000_0000,
            0,
            0,
            0,
            0,
            0,
            0x1000, // config space: ignored
            0x0200_0000,
            0xffff_ffff,
            0xffff_ffff,
            0,
            0,
            0,
            2, // overflows: ignored
        ];
        let w = host::parse_ranges(&r, 2, 2);
        assert_eq!(
            w.io,
            Some(Window {
                cpu: 0x3eff_0000,
                pci: 0,
                size: 0x1_0000
            })
        );
        assert_eq!(
            w.mem32.map(|w| (w.pci, w.size)),
            Some((0x1000_0000, 0x2eff_0000))
        );
        assert_eq!(
            w.mem64.map(|w| (w.cpu, w.size)),
            Some((0x80_0000_0000, 0x80_0000_0000))
        );
        assert!(
            host::parse_ranges(&r[..6], 2, 2).mem32.is_none(),
            "truncated row"
        );
        assert!(host::parse_ranges(&r, 3, 2).io.is_none(), "bad cell counts");
    }
);
