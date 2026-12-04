//! Generic Interrupt Controller. GICv2 and GICv3 are both supported and picked from the device
//! tree (QEMU/HVF only offers GICv3; TCG offers both).
//!
//! Interrupt IDs: 0-15 SGI (IPIs), 16-31 PPI (per-CPU, e.g. timers), 32-1019 SPI (devices).
//! Every interrupt is configured as non-secure group 1 with one priority; no nesting.

pub mod aic;
pub mod v2;
pub mod v3;

use crate::dtb::Fdt;
use crate::sync::Once;

pub const DEFAULT_PRIORITY: u8 = 0xa0;
pub const SPURIOUS: u32 = 1020;

/// An acknowledged interrupt; must be handed back to [`Gic::eoi`].
#[derive(Clone, Copy, Debug)]
pub struct Ack {
    pub intid: u32,
    raw: u32,
}

// Lives once in a static; the size difference between variants does not matter.
#[allow(clippy::large_enum_variant)]
pub enum Gic {
    V2(v2::GicV2),
    V3(v3::GicV3),
    AppleAic(aic::AppleAic),
}

static GIC: Once<Gic> = Once::new();

pub fn is_apple_aic() -> bool {
    matches!(GIC.get(), Some(Gic::AppleAic(_)))
}

/// Finds the interrupt controller in the device tree and initialises the distributor plus the
/// boot CPU's interface.
pub fn init(fdt: &Fdt) -> Result<&'static Gic, &'static str> {
    let gic = if let Some(node) = fdt.find_compatible("arm,gic-v3").next() {
        Gic::V3(v3::GicV3::new(&node)?)
    } else if let Some(node) = [
        "arm,cortex-a15-gic",
        "arm,gic-400",
        "arm,cortex-a9-gic",
        "arm,cortex-a7-gic",
    ]
    .iter()
    .find_map(|c| fdt.find_compatible(c).next())
    {
        Gic::V2(v2::GicV2::new(&node)?)
    } else if let Some(node) = ["apple,t7000-aic", "apple,aic"]
        .iter()
        .find_map(|c| fdt.find_compatible(c).next())
    {
        let aic = aic::AppleAic::new(&node)?;
        super::cpu::set_fiq_enabled(true);
        Gic::AppleAic(aic)
    } else {
        return Err("no supported interrupt controller in device tree");
    };
    let gic = GIC.set(gic).map_err(|_| "GIC initialised twice")?;
    gic.init_distributor();
    gic.init_cpu();
    Ok(gic)
}

/// The GIC; panics if called before [`init`].
pub fn get() -> &'static Gic {
    GIC.get().expect("GIC not initialised")
}

pub fn try_get() -> Option<&'static Gic> {
    GIC.get()
}

impl Gic {
    pub fn version(&self) -> u8 {
        match self {
            Gic::V2(_) => 2,
            Gic::V3(_) => 3,
            Gic::AppleAic(_) => 1,
        }
    }

    fn init_distributor(&self) {
        match self {
            Gic::V2(g) => g.init_distributor(),
            Gic::V3(g) => g.init_distributor(),
            Gic::AppleAic(a) => a.init_distributor(),
        }
    }

    /// Per-CPU interface setup; every CPU calls this once while coming online.
    pub fn init_cpu(&self) {
        match self {
            Gic::V2(g) => g.init_cpu(),
            Gic::V3(g) => g.init_cpu(),
            Gic::AppleAic(a) => a.init_cpu(),
        }
    }

    /// Number of interrupt IDs the distributor implements (including SGIs/PPIs).
    pub fn num_irqs(&self) -> u32 {
        match self {
            Gic::V2(g) => g.num_irqs(),
            Gic::V3(g) => g.num_irqs(),
            Gic::AppleAic(a) => a.num_irqs(),
        }
    }

    /// Acknowledges the highest-priority pending interrupt; `None` if spurious.
    #[inline]
    pub fn ack(&self) -> Option<Ack> {
        let raw = match self {
            Gic::V2(g) => g.ack(),
            Gic::V3(_) => v3::ack(),
            Gic::AppleAic(a) => a.ack(),
        };
        let intid = raw & 0x3ff;
        if intid >= SPURIOUS {
            None
        } else {
            Some(Ack { intid, raw })
        }
    }

    #[inline]
    pub fn eoi(&self, ack: Ack) {
        match self {
            Gic::V2(g) => g.eoi(ack.raw),
            Gic::V3(_) => v3::eoi(ack.raw),
            Gic::AppleAic(a) => a.eoi(ack.raw),
        }
    }

    /// Enables `intid`. SGIs/PPIs are banked: this affects the calling CPU only.
    pub fn enable(&self, intid: u32) {
        match self {
            Gic::V2(g) => g.set_enabled(intid, true),
            Gic::V3(g) => g.set_enabled(intid, true),
            Gic::AppleAic(a) => a.set_enabled(intid, true),
        }
    }

    pub fn disable(&self, intid: u32) {
        match self {
            Gic::V2(g) => g.set_enabled(intid, false),
            Gic::V3(g) => g.set_enabled(intid, false),
            Gic::AppleAic(a) => a.set_enabled(intid, false),
        }
    }

    /// Edge (true) or level (false) triggered. Only meaningful for PPIs/SPIs.
    pub fn set_trigger(&self, intid: u32, edge: bool) {
        match self {
            Gic::V2(g) => g.set_trigger(intid, edge),
            Gic::V3(g) => g.set_trigger(intid, edge),
            Gic::AppleAic(_) => {}
        }
    }

    /// Routes SPI `intid` to CPU `cpu` (kernel CPU index).
    pub fn set_target(&self, intid: u32, cpu: usize) {
        match self {
            Gic::V2(g) => g.set_target(intid, cpu),
            Gic::V3(g) => g.set_target(intid, cpu),
            Gic::AppleAic(a) => a.set_target(intid, cpu),
        }
    }

    /// Marks SPI `intid` pending by software (tests, or kicking a handler).
    pub fn set_pending(&self, intid: u32) {
        match self {
            Gic::V2(g) => g.gicd().write32(0x200 + (intid as usize / 32) * 4, 1 << (intid % 32)),
            Gic::V3(g) => g.gicd().write32(0x200 + (intid as usize / 32) * 4, 1 << (intid % 32)),
            Gic::AppleAic(a) => a.set_pending(intid),
        }
    }

    /// Sends SGI `intid` (0-15) to CPU `cpu` (kernel CPU index).
    pub fn send_sgi(&self, intid: u32, cpu: usize) {
        match self {
            Gic::V2(g) => g.send_sgi(intid, cpu),
            Gic::V3(_) => v3::send_sgi(intid, cpu),
            Gic::AppleAic(a) => a.send_sgi(intid, cpu),
        }
    }
}
