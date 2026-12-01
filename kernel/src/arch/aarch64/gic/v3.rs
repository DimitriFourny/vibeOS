//! GICv3: memory-mapped distributor (GICD) and redistributors (GICR), system-register CPU
//! interface (ICC_*).

use core::arch::asm;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use super::DEFAULT_PRIORITY;
use crate::arch::cpu;
use crate::dtb::Node;
use crate::mm::{self, mmio::MmioRegion};
use crate::percpu::{self, MAX_CPUS};
use crate::sync::SpinLock;

const GICD_CTLR: usize = 0x0000;
const GICD_TYPER: usize = 0x0004;
const GICD_IGROUPR: usize = 0x0080;
const GICD_ISENABLER: usize = 0x0100;
const GICD_ICENABLER: usize = 0x0180;
const GICD_IPRIORITYR: usize = 0x0400;
const GICD_ICFGR: usize = 0x0c00;
const GICD_IROUTER: usize = 0x6000;
const GICD_CTLR_RWP: u32 = 1 << 31;
const GICD_CTLR_ARE: u32 = 1 << 4;
const GICD_CTLR_G1: u32 = 1 << 1;
const GICD_CTLR_G0: u32 = 1;

const GICR_CTLR: usize = 0x0000;
const GICR_TYPER: usize = 0x0008;
const GICR_WAKER: usize = 0x0014;
const GICR_SGI: usize = 0x10000;
const GICR_IGROUPR0: usize = GICR_SGI + 0x0080;
const GICR_ISENABLER0: usize = GICR_SGI + 0x0100;
const GICR_ICENABLER0: usize = GICR_SGI + 0x0180;
const GICR_IPRIORITYR: usize = GICR_SGI + 0x0400;
const GICR_ICFGR1: usize = GICR_SGI + 0x0c04;
const GICR_CTLR_RWP: u32 = 1 << 3;

pub struct GicV3 {
    gicd: MmioRegion,
    gicr: MmioRegion,
    stride: usize,
    nirqs: u32,
    /// Offset of each CPU's redistributor inside `gicr` (+1; 0 = unknown).
    rdist: [AtomicUsize; MAX_CPUS],
    /// Target CPU of each SPI (kernel CPU index), applied when the SPI is enabled.
    spi_target: [AtomicU8; 1020],
    lock: SpinLock<()>,
}

impl GicV3 {
    pub fn new(node: &Node) -> Result<Self, &'static str> {
        let mut reg = node.reg();
        let (dpa, dlen) = reg.next().ok_or("GICv3: missing distributor reg")?;
        let (rpa, rlen) = reg.next().ok_or("GICv3: missing redistributor reg")?;
        let gicd = mm::ioremap(dpa as usize, dlen as usize).map_err(|_| "GICv3: ioremap GICD")?;
        let gicr = mm::ioremap(rpa as usize, rlen as usize).map_err(|_| "GICv3: ioremap GICR")?;
        let stride = match node.prop_u64("redistributor-stride") {
            Some(s) if s != 0 => s as usize,
            // TYPER.VLPIS: GICv4 frames add two more 64 KiB pages.
            _ if gicr.read64(GICR_TYPER) & 2 != 0 => 0x40000,
            _ => 0x20000,
        };
        let nirqs = (((gicd.read32(GICD_TYPER) & 0x1f) + 1) * 32).min(1020);
        Ok(Self {
            gicd,
            gicr,
            stride,
            nirqs,
            rdist: [const { AtomicUsize::new(0) }; MAX_CPUS],
            spi_target: [const { AtomicU8::new(0) }; 1020],
            lock: SpinLock::new(()),
        })
    }

    pub fn gicd(&self) -> MmioRegion {
        self.gicd
    }

    pub fn num_irqs(&self) -> u32 {
        self.nirqs
    }

    fn wait_rwp(&self) {
        while self.gicd.read32(GICD_CTLR) & GICD_CTLR_RWP != 0 {
            core::hint::spin_loop();
        }
    }

    /// Every distributor access is a trap to QEMU under HVF (~2 us each), so per-SPI priority
    /// and routing are written lazily when an SPI is enabled rather than for all ~1000 SPIs.
    pub fn init_distributor(&self) {
        self.gicd.write32(GICD_CTLR, 0);
        self.wait_rwp();
        for i in (32..self.nirqs).step_by(32) {
            self.gicd
                .write32(GICD_ICENABLER + (i as usize / 8), 0xffff_ffff);
            self.gicd
                .write32(GICD_IGROUPR + (i as usize / 8), 0xffff_ffff);
        }
        for i in (32..self.nirqs).step_by(16) {
            self.gicd.write32(GICD_ICFGR + (i as usize / 4), 0);
        }
        self.wait_rwp();
        self.gicd.write32(GICD_CTLR, GICD_CTLR_ARE);
        self.wait_rwp();
        self.gicd
            .write32(GICD_CTLR, GICD_CTLR_ARE | GICD_CTLR_G1 | GICD_CTLR_G0);
        self.wait_rwp();
    }

    fn find_rdist(&self, mpidr: u64) -> Option<usize> {
        let aff = ((mpidr >> 32) & 0xff) << 24 | (mpidr & 0xff_ffff);
        let mut off = 0;
        while off + self.stride <= self.gicr.len() {
            let typer = self.gicr.read64(off + GICR_TYPER);
            if typer >> 32 == aff {
                return Some(off);
            }
            if typer & (1 << 4) != 0 {
                break; // Last
            }
            off += self.stride;
        }
        None
    }

    fn my_rdist(&self) -> MmioRegion {
        let off = self.rdist[percpu::id()].load(Ordering::Relaxed);
        assert!(off != 0, "GICv3: redistributor of this CPU not initialised");
        self.gicr.subregion(off - 1, self.stride)
    }

    pub fn init_cpu(&self) {
        let off = self
            .find_rdist(cpu::mpidr())
            .expect("GICv3: no redistributor for this CPU");
        self.rdist[percpu::id()].store(off + 1, Ordering::Relaxed);
        let r = self.gicr.subregion(off, self.stride);
        // Wake the redistributor.
        r.write32(GICR_WAKER, r.read32(GICR_WAKER) & !(1 << 1));
        while r.read32(GICR_WAKER) & (1 << 2) != 0 {
            core::hint::spin_loop();
        }
        r.write32(GICR_IGROUPR0, 0xffff_ffff);
        r.write32(GICR_ICENABLER0, 0xffff_0000);
        r.write32(GICR_ISENABLER0, 0x0000_ffff);
        let prio = u32::from_ne_bytes([DEFAULT_PRIORITY; 4]);
        for i in (0..32).step_by(4) {
            r.write32(GICR_IPRIORITYR + i, prio);
        }
        while r.read32(GICR_CTLR) & GICR_CTLR_RWP != 0 {
            core::hint::spin_loop();
        }
        // SAFETY: programming this CPU's GIC CPU interface (ICC_SRE_EL1, ICC_PMR_EL1,
        // ICC_BPR1_EL1, ICC_CTLR_EL1, ICC_IGRPEN1_EL1) — no memory effects.
        unsafe {
            asm!(
                "mrs {t}, S3_0_C12_C12_5",
                "orr {t}, {t}, #7",
                "msr S3_0_C12_C12_5, {t}",
                "isb",
                "mov {t}, #0xff",
                "msr S3_0_C4_C6_0, {t}",
                "msr S3_0_C12_C12_3, xzr",
                "msr S3_0_C12_C12_4, xzr",
                "mov {t}, #1",
                "msr S3_0_C12_C12_7, {t}",
                "isb",
                t = out(reg) _,
                options(nostack, preserves_flags)
            );
        }
    }

    pub fn set_enabled(&self, intid: u32, on: bool) {
        let bit = 1u32 << (intid % 32);
        if intid < 32 {
            let r = self.my_rdist();
            r.write32(if on { GICR_ISENABLER0 } else { GICR_ICENABLER0 }, bit);
        } else if on {
            self.gicd
                .write8(GICD_IPRIORITYR + intid as usize, DEFAULT_PRIORITY);
            self.route(intid);
            self.gicd
                .write32(GICD_ISENABLER + (intid as usize / 32) * 4, bit);
        } else {
            self.gicd
                .write32(GICD_ICENABLER + (intid as usize / 32) * 4, bit);
        }
    }

    fn route(&self, intid: u32) {
        let cpu = self.spi_target[intid as usize].load(Ordering::Relaxed) as usize;
        let mpidr = percpu::get(cpu).mpidr();
        self.gicd
            .write64(GICD_IROUTER + 8 * intid as usize, affinity_route(mpidr));
    }

    pub fn set_trigger(&self, intid: u32, edge: bool) {
        if intid < 16 {
            return;
        }
        let _g = self.lock.lock();
        let shift = (intid % 16) * 2 + 1;
        let (region, off) = if intid < 32 {
            (self.my_rdist(), GICR_ICFGR1)
        } else {
            (self.gicd, GICD_ICFGR + (intid as usize / 16) * 4)
        };
        let v = region.read32(off);
        region.write32(
            off,
            if edge {
                v | (1 << shift)
            } else {
                v & !(1 << shift)
            },
        );
    }

    pub fn set_target(&self, intid: u32, cpu: usize) {
        if intid < 32 {
            return;
        }
        self.spi_target[intid as usize].store(cpu as u8, Ordering::Relaxed);
        self.route(intid);
    }
}

/// GICD_IROUTER value for an MPIDR (Aff3 moves to bits 39:32).
fn affinity_route(mpidr: u64) -> u64 {
    (mpidr & 0xff_00ff_ffff) & !(1 << 31)
}

#[inline]
pub fn ack() -> u32 {
    let v: u64;
    // SAFETY: reading ICC_IAR1_EL1 acknowledges the interrupt; no memory effects.
    unsafe { asm!("mrs {0}, S3_0_C12_C12_0", out(reg) v, options(nostack, preserves_flags)) };
    v as u32
}

#[inline]
pub fn eoi(intid: u32) {
    // SAFETY: writing ICC_EOIR1_EL1 completes the interrupt.
    unsafe {
        asm!("msr S3_0_C12_C12_1, {0}", "isb", in(reg) intid as u64, options(nostack, preserves_flags))
    };
}

pub fn send_sgi(intid: u32, cpu: usize) {
    let mpidr = percpu::get(cpu).mpidr();
    let aff0 = mpidr & 0xff;
    let v = (1u64 << (aff0 & 0xf))
        | ((mpidr >> 8) & 0xff) << 16
        | ((intid as u64) & 0xf) << 24
        | ((mpidr >> 16) & 0xff) << 32
        | (aff0 >> 4) << 44
        | ((mpidr >> 32) & 0xff) << 48;
    // SAFETY: writing ICC_SGI1R_EL1 sends an SGI; the DSB makes prior writes (run-queue updates)
    // visible to the target before it takes the interrupt.
    unsafe {
        asm!("dsb ish", "msr S3_0_C12_C11_5, {0}", "isb", in(reg) v, options(nostack, preserves_flags))
    };
}
