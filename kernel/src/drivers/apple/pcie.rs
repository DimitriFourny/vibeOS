//! Apple T7000 PCIe + DART IOMMU + Broadcom BCM43455 Wi-Fi Phase 1 bring-up (`apple,t7000-pcie`).
//!
//! Phase 1 safely powers on the DART IOMMU (`iommu@602002000`) and PCIe Root Complex
//! (`pcie@610000000`) PMGR domains, inspects the `pci@1,0` / `wifi@0,0` (`pci14e4,43ab`) DTB
//! metadata (board type, PERST# & WAKE GPIOs), and checks port link status without risking an
//! SError on unlinked ECAM space.

use crate::mm;
use crate::{dtb, info, warn};

const PORT_LINKSTS: usize = 0x208;
const PORT_LINKSTS_UP: u32 = 1 << 0;

pub fn init() {
    let fdt = dtb::get();
    let Some(pcie) = fdt.find_compatible("apple,t7000-pcie").next() else {
        return;
    };

    // Enable DART IOMMU power domain first (shared by PCIe port1).
    if let Some(dart) = fdt.find_path("/soc/iommu@602002000") {
        super::pmgr::enable_node_power(&dart);
        info!("apple-dart: powered on PCIe DART IOMMU at 0x602002000");
    }

    // Enable all PCIe PMGR power domains (0x35, 0x37, 0x38 on n61).
    super::pmgr::enable_node_power(&pcie);

    // Log Wi-Fi child metadata if present.
    if let Some(wifi) = fdt.find_compatible("pci14e4,43ab").next() {
        let board = wifi.prop_str("brcm,board-type").unwrap_or("unknown");
        info!(
            "apple-pcie: found Broadcom BCM43455 Wi-Fi node (pci14e4,43ab, board={})",
            board
        );
    }

    // Reg entries: [0]=config (ECAM), [1]=rc, [2]=port0, [3]=port1.
    let mut regs = pcie.reg();
    let cfg = regs.next();
    let rc = regs.next();
    let _port0 = regs.next();
    let port1 = regs.next();

    if let (Some((rc_pa, rc_len)), Some((p1_pa, p1_len))) = (rc, port1) {
        let Ok(_rc_mmio) = mm::ioremap(rc_pa as usize, (rc_len as usize).max(0x2000)) else {
            warn!("apple-pcie: ioremap rc {:#x} failed", rc_pa);
            return;
        };
        let Ok(p1_mmio) = mm::ioremap(p1_pa as usize, (p1_len as usize).max(0x1000)) else {
            warn!("apple-pcie: ioremap port1 {:#x} failed", p1_pa);
            return;
        };
        let link_sts = p1_mmio.read32(PORT_LINKSTS);
        let link_up = (link_sts & PORT_LINKSTS_UP) != 0;
        info!(
            "apple-pcie: RC={:#x} port1={:#x} link_sts={:#x} (link_up={})",
            rc_pa, p1_pa, link_sts, link_up
        );
        // Only probe ECAM bus 1 dev 0 fn 0 if the physical PCIe link is already trained.
        if link_up
            && let Some((cfg_pa, _)) = cfg
            && let Ok(ecam) = mm::ioremap((cfg_pa as usize) + 0x10_0000, 0x1000)
        {
            let vid_did = ecam.read32(0x00);
            info!("apple-pcie: bus1 dev0 VID:DID = {:#010x}", vid_did);
        }
    }
}
