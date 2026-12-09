//! Apple T7000 DART IOMMU driver (`apple,t7000-dart` / `apple,s5l8960x-dart`).
//!
//! Powers on and inspects the PCIe DART IOMMU (`iommu@602002000`) used by the Broadcom
//! BCM43455 Wi-Fi controller on iPhone 6 (`n61`).

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;
use crate::{dtb, info, warn};

const DART_PARAMS1: usize = 0x00;
const DART_PARAMS2: usize = 0x04;
const S5L8960X_PAGE_SHIFT: u32 = 12;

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
    let mapped = resolve_iommu_map(fdt, &pcie, 0x100);
    let Some(node) = mapped
        .map(|(node, _)| node)
        .or_else(|| {
            pcie.prop_u32("iommus")
                .and_then(|phandle| fdt.find_phandle(phandle))
        })
        .or_else(|| {
            let n = LEGACY_DART
                .iter()
                .find(|(compat, _)| pcie.is_compatible(compat))
                .and_then(|(_, path)| fdt.find_path(path));
            if n.is_some() {
                warn!("apple-dart: using legacy PCIe DART fallback");
            }
            n
        })
        .filter(|node| {
            node.is_compatible("apple,t7000-dart") || node.is_compatible("apple,s5l8960x-dart")
        })
    else {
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

    let (page_shift, bypass_supported, params) = if node.is_compatible("apple,s5l8960x-dart") {
        (S5L8960X_PAGE_SHIFT, false, None)
    } else {
        let p1 = regs.read32(DART_PARAMS1);
        let p2 = regs.read32(DART_PARAMS2);
        (((p1 >> 24) & 0xf) + 12, p2 & 1 != 0, Some((p1, p2)))
    };

    info!(
        "apple-dart: PCIe DART at {:#x} params1={:#010x} params2={:#010x} (page_shift={}, bypass={})",
        pa,
        params.map_or(0, |p| p.0),
        params.map_or(0, |p| p.1),
        page_shift,
        bypass_supported
    );
    let _ = PCIE_DART.set(AppleDart {
        regs,
        page_shift,
        bypass_supported,
    });
}

/// Resolves a PCI requester ID through a bus `iommu-map` and returns the DART plus its specifier.
pub fn resolve_pcie_iommu(requester_id: u32) -> Option<(crate::dtb::Node<'static>, [u32; 5])> {
    let fdt = dtb::get();
    let pcie = fdt.find_compatible("apple,t7000-pcie").next()?;
    resolve_iommu_map(fdt, &pcie, requester_id)
}

fn resolve_iommu_map<'a>(
    fdt: &'a vibe_fdt::Fdt<'a>,
    bus: &crate::dtb::Node<'a>,
    requester_id: u32,
) -> Option<(crate::dtb::Node<'a>, [u32; 5])> {
    let data = bus.prop("iommu-map")?;
    let mask = bus.prop_u32("iommu-map-mask").unwrap_or(u32::MAX);
    let rid = requester_id & mask;
    let cells = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_be_bytes(*b));
    let values: alloc::vec::Vec<u32> = cells.collect();
    let mut i = 0;
    while i + 8 <= values.len() {
        let (base, phandle) = (values[i], values[i + 1]);
        let spec = [
            values[i + 2],
            values[i + 3],
            values[i + 4],
            values[i + 5],
            values[i + 6],
        ];
        let count = values[i + 7];
        if count != 0 && rid >= base && rid - base < count {
            return Some((fdt.find_phandle(phandle)?, spec));
        }
        i += 8;
    }
    None
}

pub fn get() -> Option<&'static AppleDart> {
    PCIE_DART.get()
}

impl AppleDart {
    pub fn regs(&self) -> MmioRegion {
        self.regs
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_dart_iommu_map_resolves_requester_and_stream() {
        use vibe_fdt::tree::{Tree, cells};

        let mut tree = Tree::new();
        let bus = tree.root.child_or_insert("pcie@610000000");
        bus.set_prop("compatible", b"apple,t7000-pcie\0");
        bus.set_prop(
            "iommu-map",
            &cells(&[0x100, 0x39, 0, 0, 0x8000_0000, 0, 0x3fff_f000, 1]),
        );
        let dart = tree.root.child_or_insert("iommu@602002000");
        dart.set_prop("compatible", b"apple,s5l8960x-dart\0");
        dart.set_u32("phandle", 0x39);
        dart.set_u32("#iommu-cells", 5);
        let blob = tree.to_blob();
        let fdt = vibe_fdt::Fdt::new(&blob).unwrap();
        let pcie = fdt.find_compatible("apple,t7000-pcie").next().unwrap();
        let (node, stream) = resolve_iommu_map(&fdt, &pcie, 0x100).unwrap();
        assert!(node.is_compatible("apple,s5l8960x-dart"));
        assert_eq!(stream, [0, 0, 0x8000_0000, 0, 0x3fff_f000]);
        assert!(resolve_iommu_map(&fdt, &pcie, 0x9000_0000).is_none());
    }
);
