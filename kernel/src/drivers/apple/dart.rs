//! Apple T7000 DART IOMMU driver (`apple,t7000-dart` / `apple,s5l8960x-dart`).
//!
//! Powers on and inspects the PCIe DART IOMMU (`iommu@602002000`) used by the Broadcom
//! BCM43455 Wi-Fi controller on iPhone 6 (`n61`).

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;
use crate::{dtb, info, warn};

const DART_PARAMS1: usize = 0x00;
const DART_PARAMS2: usize = 0x04;

pub struct AppleDart {
    regs: MmioRegion,
    pub page_shift: u32,
    pub bypass_supported: bool,
}

// Fallback for T7000 trees without a PCIe iommus link.
const LEGACY_DART: &[(&str, &str)] = &[("apple,t7000-pcie", "/soc/iommu@602002000")];

static PCIE_DART: Once<AppleDart> = Once::new();

pub fn init() {
    if PCIE_DART.get().is_some() {
        return;
    }
    let fdt = dtb::get();
    // Resolve the PCIe consumer's IOMMU, never an unrelated display/USB DART.
    let Some(pcie) = fdt.find_compatible("apple,t7000-pcie").next() else {
        return;
    };
    let Some(node) = pcie.prop_u32("iommus")
        .and_then(|phandle| fdt.find_phandle(phandle))
        .or_else(|| LEGACY_DART.iter().find(|(compat, _)| pcie.is_compatible(compat))
            .and_then(|(_, path)| fdt.find_path(path)))
        .filter(|node| node.is_compatible("apple,t7000-dart")
            || node.is_compatible("apple,s5l8960x-dart")) else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    if let Err(e) = super::pmgr::power_on(&node) {
        warn!("apple-dart: power-on failed: {:?}", e);
        return;
    }
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x2000)) else {
        warn!("apple-dart: ioremap {:#x} failed", pa);
        return;
    };

    let p1 = regs.read32(DART_PARAMS1);
    let p2 = regs.read32(DART_PARAMS2);
    let page_shift = ((p1 >> 24) & 0xf) + 12;
    let bypass_supported = (p2 & 1) != 0;

    info!(
        "apple-dart: PCIe DART at {:#x} params1={:#010x} params2={:#010x} (page_shift={}, bypass={})",
        pa, p1, p2, page_shift, bypass_supported
    );
    let _ = PCIE_DART.set(AppleDart {
        regs,
        page_shift,
        bypass_supported,
    });
}

pub fn get() -> Option<&'static AppleDart> {
    PCIE_DART.get()
}

impl AppleDart {
    pub fn regs(&self) -> MmioRegion {
        self.regs
    }
}
