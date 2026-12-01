//! GICv2: memory-mapped distributor (GICD) and CPU interface (GICC).

use core::sync::atomic::{AtomicU8, Ordering};

use super::DEFAULT_PRIORITY;
use crate::dtb::Node;
use crate::mm::{self, mmio::MmioRegion};
use crate::percpu::{self, MAX_CPUS};
use crate::sync::SpinLock;

const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_ISENABLER: usize = 0x100;
const GICD_ICENABLER: usize = 0x180;
const GICD_IPRIORITYR: usize = 0x400;
const GICD_ITARGETSR: usize = 0x800;
const GICD_ICFGR: usize = 0xc00;
const GICD_SGIR: usize = 0xf00;

const GICC_CTLR: usize = 0x00;
const GICC_PMR: usize = 0x04;
const GICC_BPR: usize = 0x08;
const GICC_IAR: usize = 0x0c;
const GICC_EOIR: usize = 0x10;

pub struct GicV2 {
    gicd: MmioRegion,
    gicc: MmioRegion,
    nirqs: u32,
    /// CPU interface mask (ITARGETSR encoding) per kernel CPU index.
    cpu_mask: [AtomicU8; MAX_CPUS],
    /// Serialises read-modify-write of shared distributor registers.
    lock: SpinLock<()>,
}

impl GicV2 {
    pub fn new(node: &Node) -> Result<Self, &'static str> {
        let mut reg = node.reg();
        let (dpa, dlen) = reg.next().ok_or("GICv2: missing distributor reg")?;
        let (cpa, clen) = reg.next().ok_or("GICv2: missing CPU interface reg")?;
        let gicd = mm::ioremap(dpa as usize, dlen as usize).map_err(|_| "GICv2: ioremap GICD")?;
        let gicc = mm::ioremap(cpa as usize, (clen as usize).max(0x2000))
            .map_err(|_| "GICv2: ioremap GICC")?;
        let nirqs = (((gicd.read32(GICD_TYPER) & 0x1f) + 1) * 32).min(1020);
        Ok(Self {
            gicd,
            gicc,
            nirqs,
            cpu_mask: [const { AtomicU8::new(0) }; MAX_CPUS],
            lock: SpinLock::new(()),
        })
    }

    pub fn gicd(&self) -> MmioRegion {
        self.gicd
    }

    pub fn num_irqs(&self) -> u32 {
        self.nirqs
    }

    pub fn init_distributor(&self) {
        self.gicd.write32(GICD_CTLR, 0);
        let boot_mask = self.gicd.read32(GICD_ITARGETSR) & 0xff;
        for i in (32..self.nirqs).step_by(32) {
            self.gicd
                .write32(GICD_ICENABLER + (i as usize / 8), 0xffff_ffff);
        }
        let prio = u32::from_ne_bytes([DEFAULT_PRIORITY; 4]);
        for i in (32..self.nirqs).step_by(4) {
            self.gicd.write32(GICD_IPRIORITYR + i as usize, prio);
            self.gicd
                .write32(GICD_ITARGETSR + i as usize, boot_mask * 0x0101_0101);
        }
        for i in (32..self.nirqs).step_by(16) {
            self.gicd.write32(GICD_ICFGR + (i as usize / 4), 0); // level-triggered
        }
        self.gicd.write32(GICD_CTLR, 0b11);
    }

    pub fn init_cpu(&self) {
        let mask = (self.gicd.read32(GICD_ITARGETSR) & 0xff) as u8;
        self.cpu_mask[percpu::id()].store(mask, Ordering::Relaxed);
        self.gicd.write32(GICD_ICENABLER, 0xffff_0000);
        self.gicd.write32(GICD_ISENABLER, 0x0000_ffff);
        let prio = u32::from_ne_bytes([DEFAULT_PRIORITY; 4]);
        for i in (0..32).step_by(4) {
            self.gicd.write32(GICD_IPRIORITYR + i, prio);
        }
        self.gicc.write32(GICC_PMR, 0xff);
        self.gicc.write32(GICC_BPR, 0);
        self.gicc.write32(GICC_CTLR, 0b11);
    }

    #[inline]
    pub fn ack(&self) -> u32 {
        self.gicc.read32(GICC_IAR)
    }

    #[inline]
    pub fn eoi(&self, raw: u32) {
        self.gicc.write32(GICC_EOIR, raw);
    }

    pub fn set_enabled(&self, intid: u32, on: bool) {
        let reg = if on { GICD_ISENABLER } else { GICD_ICENABLER };
        self.gicd
            .write32(reg + (intid as usize / 32) * 4, 1 << (intid % 32));
    }

    pub fn set_trigger(&self, intid: u32, edge: bool) {
        if intid < 16 {
            return;
        }
        let _g = self.lock.lock();
        let off = GICD_ICFGR + (intid as usize / 16) * 4;
        let shift = (intid % 16) * 2 + 1;
        let v = self.gicd.read32(off);
        self.gicd.write32(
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
        let mask = self.cpu_mask[cpu].load(Ordering::Relaxed) as u32;
        let _g = self.lock.lock();
        let off = GICD_ITARGETSR + (intid as usize & !3);
        let shift = (intid % 4) * 8;
        let v = self.gicd.read32(off) & !(0xff << shift);
        self.gicd.write32(off, v | (mask << shift));
    }

    pub fn send_sgi(&self, intid: u32, cpu: usize) {
        let mask = self.cpu_mask[cpu].load(Ordering::Relaxed) as u32;
        // SGI delivery must observe prior memory writes (e.g. a run-queue push).
        crate::arch::cpu::dsb_ish();
        self.gicd.write32(GICD_SGIR, (mask << 16) | (intid & 0xf));
    }
}
