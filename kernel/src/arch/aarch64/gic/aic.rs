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
const AIC_IPI_ACK: usize = 0x200c;
#[cfg_attr(not(feature = "selftest"), allow(dead_code))]
const AIC_IPI_MASK_SET: usize = 0x2024;
const AIC_IPI_MASK_CLR: usize = 0x2028;

const AIC_TARGET_CPU: usize = 0x3000;
const AIC_SW_SET: usize = 0x4000;
const AIC_SW_CLR: usize = 0x4080;
const AIC_MASK_SET: usize = 0x4100;
const AIC_MASK_CLR: usize = 0x4180;

const AIC_EVENT_TYPE_HW: u32 = 1;
const AIC_EVENT_TYPE_IPI: u32 = 4;

const AIC_EVENT_IPI_OTHER: u32 = 1;
const AIC_EVENT_IPI_SELF: u32 = 2;

const AIC_IPI_OTHER: u32 = 1 << 0;
const AIC_IPI_SELF: u32 = 1 << 31;

/// High bits carried in `Ack::raw` (above the 10-bit `intid`) so `eoi()` knows which
/// auto-masked IPI source to unmask in `AIC_IPI_MASK_CLR`.
const AIC_RAW_IPI_OTHER: u32 = 1 << 16;
const AIC_RAW_IPI_SELF: u32 = 1 << 17;

const SPI_BASE: u32 = 32;
const ENABLED_WORDS: usize = 32; // 1024 hardware IRQ bits (> SPURIOUS - SPI_BASE).

/// AIC v1 has a single "other" IPI per CPU and no payload, so the IPI kinds (`irq::Ipi`, intid
/// 0..31) a CPU still has to handle are kept here: set before the send, taken at the ack.
static PENDING_IPIS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
const IPI_STOP: u32 = 1;

/// Lock-free software enable bitmap for hardware IRQs (`0..1024`).
///
/// AIC v1 hardware automatically masks a hardware IRQ when `AIC_EVENT` is read. Tracking the
/// logical enable state here ensures `eoi()` only unmasks IRQs that are still enabled — so
/// `irq::dispatch()` disabling an unhandled IRQ (or a driver masking its IRQ in top-half)
/// does not get undone on EOI.
struct EnabledMask {
    bits: [AtomicU32; ENABLED_WORDS],
}

impl EnabledMask {
    const fn new() -> Self {
        Self {
            bits: [const { AtomicU32::new(0) }; ENABLED_WORDS],
        }
    }

    fn clear_all(&self) {
        for word in &self.bits {
            word.store(0, Ordering::Release);
        }
    }

    fn set(&self, hw: usize, enable: bool) {
        let Some(word) = self.bits.get(hw / 32) else {
            return;
        };
        let bit = 1u32 << (hw % 32);
        if enable {
            word.fetch_or(bit, Ordering::Release);
        } else {
            word.fetch_and(!bit, Ordering::Release);
        }
    }

    #[inline]
    fn is_enabled(&self, hw: usize) -> bool {
        self.bits
            .get(hw / 32)
            .is_some_and(|w| (w.load(Ordering::Acquire) & (1u32 << (hw % 32))) != 0)
    }
}

/// Maps an `AIC_EVENT` IPI number (`AIC_EVENT_IPI_*`) to `(hw_ipi_bit, raw_eoi_flag)`.
#[inline]
fn decode_ipi_event(ev_num: u32) -> Option<(u32, u32)> {
    match ev_num {
        AIC_EVENT_IPI_OTHER => Some((AIC_IPI_OTHER, AIC_RAW_IPI_OTHER)),
        AIC_EVENT_IPI_SELF => Some((AIC_IPI_SELF, AIC_RAW_IPI_SELF)),
        _ => None,
    }
}

/// Picks the highest-priority pending software IPI (`IPI_STOP` wins over reschedule).
#[inline]
fn select_pending_ipi(kinds: u32) -> u32 {
    if kinds & (1 << IPI_STOP) != 0 {
        IPI_STOP
    } else {
        0
    }
}

/// Decodes which IPI mask bit(s) `eoi()` must write to `AIC_IPI_MASK_CLR`.
#[inline]
fn eoi_ipi_mask(raw: u32) -> u32 {
    let mut mask = 0u32;
    if raw & AIC_RAW_IPI_OTHER != 0 {
        mask |= AIC_IPI_OTHER;
    }
    if raw & AIC_RAW_IPI_SELF != 0 {
        mask |= AIC_IPI_SELF;
    }
    mask
}

/// Computes the `AIC_IPI_SEND` register value for sending an IPI from `cur_cpu` to `target_cpu`
/// (with hardware Aff0 ID `target_hw_cpu`). Returns `None` if `target_hw_cpu >= 31`.
#[inline]
fn ipi_send_mask(cur_cpu: usize, target_cpu: usize, target_hw_cpu: usize) -> Option<u32> {
    if cur_cpu == target_cpu {
        Some(AIC_IPI_SELF)
    } else if target_hw_cpu < 31 {
        Some(1u32 << target_hw_cpu)
    } else {
        None
    }
}

#[inline]
fn hw_cpu_id(cpu: usize) -> usize {
    if cpu < crate::percpu::MAX_CPUS {
        (crate::percpu::get(cpu).mpidr() & 0xff) as usize
    } else {
        cpu
    }
}

pub struct AppleAic {
    regs: MmioRegion,
    nr_hw_irqs: u32,
    enabled: EnabledMask,
}

impl AppleAic {
    pub fn new(node: &Node) -> Result<Self, &'static str> {
        let (pa, len) = node.reg().next().ok_or("AIC: missing reg")?;
        let regs = mm::ioremap(pa as usize, (len as usize).max(0x8000))
            .map_err(|_| "AIC: ioremap failed")?;
        let info = regs.read32(AIC_INFO);
        let nr_hw_irqs = (info & 0xffff).min(super::SPURIOUS - SPI_BASE);
        Ok(Self {
            regs,
            nr_hw_irqs,
            enabled: EnabledMask::new(),
        })
    }

    pub fn num_irqs(&self) -> u32 {
        SPI_BASE + self.nr_hw_irqs
    }

    pub fn init_distributor(&self) {
        // Mask all hardware IRQs, clear any bootloader-left software-pending latches,
        // and route all lines to the boot CPU by default.
        self.enabled.clear_all();
        let words = self.nr_hw_irqs.div_ceil(32) as usize;
        for w in 0..words {
            self.regs.write32(AIC_MASK_SET + w * 4, 0xffff_ffff);
            self.regs.write32(AIC_SW_CLR + w * 4, 0xffff_ffff);
        }
        let boot_hw = hw_cpu_id(0);
        let target_mask = if boot_hw < 32 { 1u32 << boot_hw } else { 1 };
        for i in 0..self.nr_hw_irqs as usize {
            self.regs.write32(AIC_TARGET_CPU + i * 4, target_mask);
        }
        self.regs.write32(AIC_CONFIG, AIC_CONFIG_ENABLE);
    }

    pub fn init_cpu(&self) {
        // Acknowledge any pending IPIs and unmask both remote and self IPI delivery.
        let ipis = AIC_IPI_OTHER | AIC_IPI_SELF;
        self.regs.write32(AIC_IPI_ACK, ipis);
        self.regs.write32(AIC_IPI_MASK_CLR, ipis);
    }

    #[inline]
    pub fn ack(&self) -> u32 {
        let ev = self.regs.read32(AIC_EVENT);
        let ev_type = (ev >> 16) & 0xffff;
        let ev_num = ev & 0xffff;
        match ev_type {
            AIC_EVENT_TYPE_HW if ev_num < self.nr_hw_irqs => SPI_BASE + ev_num,
            AIC_EVENT_TYPE_IPI => {
                let Some((ipi_bit, raw_flag)) = decode_ipi_event(ev_num) else {
                    return super::SPURIOUS;
                };
                // Clear pending latch before draining PENDING_IPIS so a concurrent sender
                // arriving after the swap latches a new hardware IPI.
                self.regs.write32(AIC_IPI_ACK, ipi_bit);
                let cpu = crate::percpu::id() % PENDING_IPIS.len();
                let kinds = PENDING_IPIS[cpu].swap(0, Ordering::AcqRel);
                raw_flag | select_pending_ipi(kinds)
            }
            _ => super::SPURIOUS,
        }
    }

    #[inline]
    pub fn eoi(&self, raw: u32) {
        // AIC v1 automatically masks both IPIs and hardware IRQs when `AIC_EVENT` is read.
        let ipi_mask = eoi_ipi_mask(raw);
        if ipi_mask != 0 {
            self.regs.write32(AIC_IPI_MASK_CLR, ipi_mask);
            return;
        }
        let intid = raw & 0x3ff;
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs {
            let hw = (intid - SPI_BASE) as usize;
            if self.enabled.is_enabled(hw) {
                self.regs
                    .write32(AIC_MASK_CLR + (hw / 32) * 4, 1 << (hw % 32));
            }
        }
    }

    pub fn set_enabled(&self, intid: u32, enable: bool) {
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs {
            let hw = (intid - SPI_BASE) as usize;
            self.enabled.set(hw, enable);
            let reg = if enable { AIC_MASK_CLR } else { AIC_MASK_SET };
            self.regs.write32(reg + (hw / 32) * 4, 1 << (hw % 32));
        }
    }

    pub fn set_target(&self, intid: u32, cpu: usize) {
        let hw_cpu = hw_cpu_id(cpu);
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs && hw_cpu < 32 {
            let hw = (intid - SPI_BASE) as usize;
            self.regs.write32(AIC_TARGET_CPU + hw * 4, 1u32 << hw_cpu);
        }
    }

    pub fn set_pending(&self, intid: u32) {
        if intid >= SPI_BASE && intid < SPI_BASE + self.nr_hw_irqs {
            let hw = (intid - SPI_BASE) as usize;
            self.regs.write32(AIC_SW_SET + (hw / 32) * 4, 1 << (hw % 32));
        }
    }

    pub fn send_sgi(&self, intid: u32, cpu: usize) {
        if cpu < PENDING_IPIS.len()
            && let Some(mask) = ipi_send_mask(crate::percpu::id(), cpu, hw_cpu_id(cpu))
        {
            if intid < 32 {
                PENDING_IPIS[cpu].fetch_or(1 << intid, Ordering::AcqRel);
            }
            self.regs.write32(AIC_IPI_SEND, mask);
        }
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_aic_register_offsets_and_ipi_decoding() {
        // Verify hardware AIC v1 per-core IPI and distributor register offsets.
        assert_eq!(AIC_IPI_SEND, 0x2008);
        assert_eq!(AIC_IPI_ACK, 0x200c);
        assert_eq!(AIC_IPI_MASK_SET, 0x2024);
        assert_eq!(AIC_IPI_MASK_CLR, 0x2028);
        assert_eq!(AIC_SW_CLR, 0x4080);

        let (other_bit, other_raw) = decode_ipi_event(AIC_EVENT_IPI_OTHER).unwrap();
        assert_eq!(other_bit, AIC_IPI_OTHER);
        assert_eq!(eoi_ipi_mask(other_raw), AIC_IPI_OTHER);
        assert_eq!((other_raw | IPI_STOP) & 0x3ff, IPI_STOP);

        let (self_bit, self_raw) = decode_ipi_event(AIC_EVENT_IPI_SELF).unwrap();
        assert_eq!(self_bit, AIC_IPI_SELF);
        assert_eq!(eoi_ipi_mask(self_raw), AIC_IPI_SELF);
        assert_eq!(self_raw & 0x3ff, 0);

        assert!(decode_ipi_event(0).is_none());
        assert!(decode_ipi_event(3).is_none());

        assert_eq!(select_pending_ipi(0), 0);
        assert_eq!(select_pending_ipi(1 << 0), 0);
        assert_eq!(select_pending_ipi((1 << 0) | (1 << IPI_STOP)), IPI_STOP);

        assert_eq!(ipi_send_mask(0, 0, 0), Some(AIC_IPI_SELF));
        assert_eq!(ipi_send_mask(0, 1, 1), Some(1 << 1));
        assert_eq!(ipi_send_mask(0, 2, 2), Some(1 << 2));
        assert_eq!(ipi_send_mask(0, 31, 31), None);
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_aic_eoi_respects_disabled_irqs() {
        let mask = EnabledMask::new();
        assert!(!mask.is_enabled(0));
        assert!(!mask.is_enabled(182));

        // Enabling an IRQ marks it eligible for unmask on EOI.
        mask.set(182, true);
        assert!(mask.is_enabled(182));
        assert!(!mask.is_enabled(181));

        // Disabling an IRQ (e.g., unhandled IRQ in `irq::dispatch` or top-half disable)
        // must prevent `eoi()` from re-enabling it.
        mask.set(182, false);
        assert!(!mask.is_enabled(182));

        // Re-enabling and clearing all work cleanly, and out-of-range indices are ignored.
        mask.set(0, true);
        mask.set(1023, true);
        mask.set(1024, true);
        assert!(mask.is_enabled(0));
        assert!(mask.is_enabled(1023));
        assert!(!mask.is_enabled(1024));
        mask.clear_all();
        assert!(!mask.is_enabled(0));
        assert!(!mask.is_enabled(1023));
    }
);
