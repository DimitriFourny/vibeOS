//! Apple Interrupt Controller v1 (AIC, T7000/A8 .. M1).
//!
//! Hardware IRQs arrive on the standard ARM IRQ vector and are acknowledged via `AIC_EVENT`.
//! On Apple Silicon, the ARM generic timer (`CNTV_*`) is delivered directly to the CPU's FIQ
//! line rather than through AIC's hardware IRQ array; FIQs are handled in `exceptions::el{0,1}_fiq`.

use core::sync::atomic::{AtomicU32, Ordering};

use crate::dtb::Node;
use crate::mm::{self, mmio::MmioRegion};

const AIC_INFO: usize = 0x0004;
const AIC_CONFIG: usize = 0x0010;
const AIC_CONFIG_ENABLE: u32 = 1 << 0;

const AIC_EVENT: usize = 0x2004;
const AIC_IPI_SEND: usize = 0x2008;
const AIC_IPI_ACK: usize = 0x2018;
const AIC_IPI_MASK_CLR: usize = 0x2024;

const AIC_TARGET_CPU: usize = 0x3000;
const AIC_SW_SET: usize = 0x4000;
const AIC_MASK_SET: usize = 0x4100;
const AIC_MASK_CLR: usize = 0x4180;

const AIC_EVENT_TYPE_HW: u32 = 1;
const AIC_EVENT_TYPE_IPI: u32 = 4;

const SPI_BASE: u32 = 32;

/// AIC v1 has a single "other" IPI per CPU and no payload, so the IPI kinds (`irq::Ipi`, intid
/// 0..31) a CPU still has to handle are kept here: set before the send, taken at the ack.
static PENDING_IPIS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
const IPI_STOP: u32 = 1;

pub struct AppleAic {
    regs: MmioRegion,
    nr_hw_irqs: u32,
}

impl AppleAic {
    pub fn new(node: &Node) -> Result<Self, &'static str> {
        let (pa, len) = node.reg().next().ok_or("AIC: missing reg")?;
        let regs = mm::ioremap(pa as usize, (len as usize).max(0x8000))
            .map_err(|_| "AIC: ioremap failed")?;
        let info = regs.read32(AIC_INFO);
        let nr_hw_irqs = (info & 0xffff).min(super::SPURIOUS - SPI_BASE);
        Ok(Self { regs, nr_hw_irqs })
    }

    pub fn num_irqs(&self) -> u32 {
        SPI_BASE + self.nr_hw_irqs
    }

    pub fn init_distributor(&self) {
        // Mask all hardware IRQs and route them to CPU 0 by default.
        let words = self.nr_hw_irqs.div_ceil(32) as usize;
        for w in 0..words {
            self.regs.write32(AIC_MASK_SET + w * 4, 0xffff_ffff);
        }
        for i in 0..self.nr_hw_irqs as usize {
            self.regs.write32(AIC_TARGET_CPU + i * 4, 1);
        }
        self.regs.write32(AIC_CONFIG, AIC_CONFIG_ENABLE);
    }

    pub fn init_cpu(&self) {
        // Acknowledge any pending IPIs and unmask IPI delivery on this CPU.
        self.regs.write32(AIC_IPI_ACK, 0xffff_ffff);
        self.regs.write32(AIC_IPI_MASK_CLR, 0xffff_ffff);
    }

    #[inline]
    pub fn ack(&self) -> u32 {
        let ev = self.regs.read32(AIC_EVENT);
        let ev_type = (ev >> 16) & 0xffff;
        let ev_num = ev & 0xffff;
        match ev_type {
            AIC_EVENT_TYPE_HW if ev_num < self.nr_hw_irqs => SPI_BASE + ev_num,
            AIC_EVENT_TYPE_IPI => {
                self.regs.write32(AIC_IPI_ACK, 1 << (ev_num & 31));
                let cpu = crate::percpu::id() % PENDING_IPIS.len();
                let kinds = PENDING_IPIS[cpu].swap(0, Ordering::AcqRel);
                // Stop wins: a panicking CPU must halt the others. Anything else reschedules.
                if kinds & (1 << IPI_STOP) != 0 { IPI_STOP } else { 0 }
            }
            _ => super::SPURIOUS,
        }
    }

    #[inline]
    pub fn eoi(&self, raw: u32) {
        // AIC automatically masks a hardware IRQ on read of AIC_EVENT; unmask on EOI.
        if raw >= SPI_BASE && raw < SPI_BASE + self.nr_hw_irqs {
            let hw = (raw - SPI_BASE) as usize;
            self.regs.write32(AIC_MASK_CLR + (hw / 32) * 4, 1 << (hw % 32));
        }
    }

    pub fn set_enabled(&self, intid: u32, enable: bool) {
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs {
            let hw = (intid - SPI_BASE) as usize;
            let reg = if enable { AIC_MASK_CLR } else { AIC_MASK_SET };
            self.regs.write32(reg + (hw / 32) * 4, 1 << (hw % 32));
        }
    }

    pub fn set_target(&self, intid: u32, cpu: usize) {
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs && cpu < 32 {
            let hw = (intid - SPI_BASE) as usize;
            self.regs.write32(AIC_TARGET_CPU + hw * 4, 1u32 << cpu);
        }
    }

    pub fn set_pending(&self, intid: u32) {
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs {
            let hw = (intid - SPI_BASE) as usize;
            self.regs.write32(AIC_SW_SET + (hw / 32) * 4, 1 << (hw % 32));
        }
    }

    pub fn send_sgi(&self, intid: u32, cpu: usize) {
        if cpu < 32 {
            if intid < 32 {
                PENDING_IPIS[cpu].fetch_or(1 << intid, Ordering::AcqRel);
            }
            self.regs.write32(AIC_IPI_SEND, 1u32 << cpu);
        }
    }
}
