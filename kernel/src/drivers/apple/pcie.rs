//! Apple T7000 PCIe Root Complex & Broadcom BCM43455 Wi-Fi (`pci14e4,43ab`) bring-up.
//!
//! Phase 2 (pure Rust, zero crates):
//! - Powers on PCIe + DART PMGR domains (`0x35`, `0x37`, `0x38`)
//! - Drives `WAKE` (pin 200) and `PERST#` (pin 77) GPIOs from DTB
//! - Runs the `pcie-apple.c` port link-training sequence (`PORT_APPCLK`, `PORT_PERST`,
//!   `PORT_LTSSMCTL`, polls `PORT_LINKSTS_UP`)
//! - When link trains, configures Root Bridge `pci@1,0` and enumerates Bus 1 Dev 0 Fn 0
//!   (Broadcom BCM43455 `14e4:43ab`, BAR0 & BAR2) into `WIFI_PCI` for Phase 3 (`brcmfmac`).

use core::time::Duration;

use crate::mm;
use crate::sync::Once;
use crate::{dtb, info, sched, time, warn};

const PORT_LTSSMCTL: usize = 0x080;
const PORT_LTSSMCTL_START: u32 = 1 << 0;

const PORT_LINKSTS: usize = 0x208;
const PORT_LINKSTS_UP: u32 = 1 << 0;

const PORT_APPCLK: usize = 0x800;
const PORT_APPCLK_EN: u32 = 1 << 0;
const PORT_APPCLK_CGDIS: u32 = 1 << 8;

const PORT_PERST: usize = 0x814;
const PORT_PERST_OFF: u32 = 1 << 0;

// PCIe ECAM standard config offsets
const PCI_VID_DID: usize = 0x00;
const PCI_COMMAND: usize = 0x04;
const PCI_COMMAND_MEMORY: u32 = 1 << 1;
const PCI_COMMAND_MASTER: u32 = 1 << 2;
const PCI_CLASS_REV: usize = 0x08;
const PCI_BAR0: usize = 0x10;
const PCI_BAR2: usize = 0x18;
const PCI_BUS_NUMBERS: usize = 0x18; // Type 1 bridge: primary[7:0], sec[15:8], sub[23:16]

#[derive(Clone, Copy, Debug)]
pub struct WifiPciDevice {
    pub vendor_id: u16,
    pub device_id: u16,
    pub class_rev: u32,
    pub bar0: u64,
    pub bar0_size: u64,
    pub bar2: u64,
    pub bar2_size: u64,
}

// Fallback when the Wi-Fi node is not nested under its root port.
const LEGACY_PORTS: &[(&str, &str)] = &[("apple,t7000-pcie", "/soc/pcie@610000000/pci@1,0")];

static WIFI_PCI: Once<WifiPciDevice> = Once::new();

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn gpio_pin(prop: &[u8]) -> Option<(u32, bool)> {
    if prop.len() < 12 {
        return None;
    }
    let pin = be32(prop, 4)?;
    let flags = be32(prop, 8)?;
    Some((pin, (flags & 1) != 0))
}

/// Whether the PCIe/Wi-Fi block should be brought up for this board and command line.
/// T7000 is the iPhone 6 (n61) tree; it stays off until a Wi-Fi driver exists.
fn should_enable(root_t7000: bool, arg: Option<&str>, wifi: Option<&str>) -> bool {
    match arg {
        Some("on") => true,
        Some("off") => false,
        _ => wifi == Some("on") || !root_t7000,
    }
}

pub fn wifi_device() -> Option<&'static WifiPciDevice> {
    WIFI_PCI.get()
}

/// Asserts/deasserts the Wi-Fi endpoint's DT-described PERST# GPIO.
pub fn set_wifi_perst(asserted: bool) -> bool {
    let fdt = dtb::get();
    let Some(pcie) = fdt.find_compatible("apple,t7000-pcie").next() else {
        return false;
    };
    let port = pcie
        .children()
        .find(|n| n.children().any(|c| c.is_compatible("pci14e4,43ab")))
        .or_else(|| {
            LEGACY_PORTS
                .iter()
                .find(|(compat, _)| pcie.is_compatible(compat))
                .and_then(|(_, path)| fdt.find_path(path))
        });
    let Some((pin, active_low)) = port.and_then(|n| n.prop("reset-gpios").and_then(gpio_pin))
    else {
        return false;
    };
    super::pinctrl::set_output(pin, if asserted { !active_low } else { active_low });
    true
}

pub fn init() {
    let fdt = dtb::get();
    let Some(pcie) = fdt.find_compatible("apple,t7000-pcie").next() else {
        return;
    };

    let root_t7000 = fdt
        .root()
        .is_some_and(|root| root.is_compatible("apple,t7000"));
    if !should_enable(
        root_t7000,
        crate::bootargs::value("pcie"),
        crate::bootargs::value("wifi"),
    ) {
        // Firmware may have left the PMGR domains on.  The power-down protocol is not
        // documented by this driver, so leave those domains untouched rather than guessing.
        let mut perst_gpio = None;
        let mut wake_gpio = None;
        if let Some(p1_node) = pcie
            .children()
            .find(|port| {
                port.children()
                    .any(|child| child.is_compatible("pci14e4,43ab"))
            })
            .or_else(|| {
                LEGACY_PORTS
                    .iter()
                    .find(|(compat, _)| pcie.is_compatible(compat))
                    .and_then(|(_, path)| fdt.find_path(path))
            })
        {
            perst_gpio = p1_node.prop("reset-gpios").and_then(gpio_pin);
        }
        if let Some(wifi) = fdt.find_compatible("pci14e4,43ab").next() {
            wake_gpio = wifi.prop("device-wake-gpios").and_then(gpio_pin);
        }
        // Hold the chip in PERST# (asserted) and drop DEVICE_WAKE so it idles in reset.
        if let Some((pin, active_low)) = perst_gpio {
            super::pinctrl::set_output(pin, !active_low);
        }
        if let Some((pin, active_low)) = wake_gpio {
            super::pinctrl::set_output(pin, active_low);
        }
        info!("apple-pcie: disabled (pcie=off)");
        return;
    }

    if let Err(err) = super::pmgr::power_on(&pcie) {
        warn!("apple-pcie: power-on failed: {:?}", err);
        return;
    }
    super::dart::init();

    // Extract Wi-Fi board metadata and GPIOs from DTB.
    let mut perst_gpio: Option<(u32, bool)> = None;
    let mut wake_gpio: Option<(u32, bool)> = None;
    if let Some(p1_node) = pcie
        .children()
        .find(|port| {
            port.children()
                .any(|child| child.is_compatible("pci14e4,43ab"))
        })
        .or_else(|| {
            LEGACY_PORTS
                .iter()
                .find(|(compat, _)| pcie.is_compatible(compat))
                .and_then(|(_, path)| fdt.find_path(path))
        })
    {
        perst_gpio = p1_node.prop("reset-gpios").and_then(gpio_pin);
    }
    if let Some(wifi) = fdt.find_compatible("pci14e4,43ab").next() {
        let board = wifi.prop_str("brcm,board-type").unwrap_or("unknown");
        wake_gpio = wifi.prop("device-wake-gpios").and_then(gpio_pin);
        info!(
            "apple-pcie: Wi-Fi node pci14e4,43ab (board={}, perst={:?}, wake={:?})",
            board, perst_gpio, wake_gpio
        );
    }

    // Reg entries: [0]=config (ECAM), [1]=rc, [2]=port0, [3]=port1.
    let mut regs = pcie.reg();
    let cfg = regs.next();
    let rc = regs.next();
    let _port0 = regs.next();
    let port1 = regs.next();

    let (Some((rc_pa, rc_len)), Some((p1_pa, p1_len))) = (rc, port1) else {
        return;
    };
    let Ok(_rc_mmio) = mm::ioremap(rc_pa as usize, (rc_len as usize).max(0x2000)) else {
        warn!("apple-pcie: ioremap rc {:#x} failed", rc_pa);
        return;
    };
    let Ok(p1_mmio) = mm::ioremap(p1_pa as usize, (p1_len as usize).max(0x1000)) else {
        warn!("apple-pcie: ioremap port1 {:#x} failed", p1_pa);
        return;
    };

    // Assert WAKE high if present.
    if let Some((pin, active_low)) = wake_gpio {
        super::pinctrl::set_output(pin, !active_low);
    }

    // Check if link is already up; otherwise execute pcie-apple.c port1 link training.
    let mut link_sts = p1_mmio.read32(PORT_LINKSTS);
    if (link_sts & PORT_LINKSTS_UP) == 0 {
        let appclk = p1_mmio.read32(PORT_APPCLK);
        p1_mmio.write32(PORT_APPCLK, appclk | PORT_APPCLK_EN | PORT_APPCLK_CGDIS);

        if let Some((pin, active_low)) = perst_gpio {
            // Assert PERST# briefly, then release.
            super::pinctrl::set_output(pin, !active_low);
            sched::sleep(Duration::from_millis(5));
            super::pinctrl::set_output(pin, active_low);
        }
        let perst = p1_mmio.read32(PORT_PERST);
        p1_mmio.write32(PORT_PERST, perst | PORT_PERST_OFF);
        sched::sleep(Duration::from_millis(20));

        p1_mmio.write32(PORT_LTSSMCTL, PORT_LTSSMCTL_START);

        let deadline = time::now_ns() + 100_000_000; // 100 ms
        while time::now_ns() < deadline {
            link_sts = p1_mmio.read32(PORT_LINKSTS);
            if (link_sts & PORT_LINKSTS_UP) != 0 {
                break;
            }
            sched::sleep(Duration::from_millis(2));
        }
    }

    let link_up = (link_sts & PORT_LINKSTS_UP) != 0;
    info!(
        "apple-pcie: port1={:#x} link_sts={:#x} (link_up={})",
        p1_pa, link_sts, link_up
    );
    if !link_up {
        return;
    }

    let Some((cfg_pa, _)) = cfg else { return };
    // Configure Root Bridge pci@1,0 (Bus 0 Dev 1 Fn 0 -> ECAM + 0x8000): primary=0, sec=1, sub=1.
    if let Ok(rp) = mm::ioremap((cfg_pa as usize) + 0x8000, 0x1000) {
        let rp_vid = rp.read32(PCI_VID_DID);
        rp.write32(PCI_BUS_NUMBERS, 0x0001_0100);
        // Memory Space only. Bus Master would let the Wi-Fi firmware (an untrusted DMA master)
        // reach RAM through a DART nobody has programmed yet (it may be in bypass after
        // iBoot); set it only once a driver maps its DMA buffers in the DART.
        let cmd = rp.read32(PCI_COMMAND);
        rp.write32(
            PCI_COMMAND,
            (cmd | PCI_COMMAND_MEMORY) & !PCI_COMMAND_MASTER,
        );
        info!("apple-pcie: root bridge pci@1,0 VID:DID={:#010x}", rp_vid);
    }

    // Enumerate Bus 1 Dev 0 Fn 0 (ECAM + 0x10_0000): Broadcom BCM43455 Wi-Fi.
    if let Ok(ep) = mm::ioremap((cfg_pa as usize) + 0x10_0000, 0x1000) {
        let vd = ep.read32(PCI_VID_DID);
        let vendor_id = (vd & 0xffff) as u16;
        let device_id = ((vd >> 16) & 0xffff) as u16;
        let class_rev = ep.read32(PCI_CLASS_REV);
        let bar0 = read_bar(ep, PCI_BAR0);
        let bar2 = read_bar(ep, PCI_BAR2);
        let cmd = ep.read32(PCI_COMMAND);
        ep.write32(
            PCI_COMMAND,
            (cmd | PCI_COMMAND_MEMORY) & !PCI_COMMAND_MASTER,
        );
        let bar0_size = read_bar_size(ep, PCI_BAR0);
        let bar2_size = read_bar_size(ep, PCI_BAR2);

        let dev = WifiPciDevice {
            vendor_id,
            device_id,
            class_rev,
            bar0,
            bar0_size,
            bar2,
            bar2_size,
        };
        let _ = WIFI_PCI.set(dev);
        info!(
            "apple-pcie: enumerated Wi-Fi {:04x}:{:04x} class={:#010x} BAR0={:#x} BAR2={:#x}",
            vendor_id, device_id, class_rev, bar0, bar2
        );
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_pcie_bootarg_policy() {
        assert!(!should_enable(true, None, None));
        assert!(should_enable(true, Some("on"), None));
        assert!(!should_enable(true, Some("off"), Some("on")));
        assert!(should_enable(true, None, Some("on")));
        assert!(should_enable(false, None, None));
        assert!(!should_enable(false, Some("off"), None));
        assert!(should_enable(false, Some("on"), None));
        assert!(!should_enable(true, Some("bogus"), None));
    }
);

/// A memory BAR's address: the next register is its high half only for a 64-bit BAR (type 2).
fn read_bar(cfg: crate::mm::mmio::MmioRegion, off: usize) -> u64 {
    let lo = cfg.read32(off);
    let hi = if (lo >> 1) & 0x3 == 0x2 {
        cfg.read32(off + 4)
    } else {
        0
    };
    (u64::from(hi) << 32) | u64::from(lo & !0xf)
}

/// Probes a PCI memory BAR's length with memory decoding disabled, then restores its value.
fn read_bar_size(cfg: crate::mm::mmio::MmioRegion, off: usize) -> u64 {
    let command = cfg.read32(PCI_COMMAND);
    let low = cfg.read32(off);
    if low & 1 != 0 {
        return 0;
    }
    let wide = low & 0x6 == 0x4;
    let high = if wide { cfg.read32(off + 4) } else { 0 };
    cfg.write32(PCI_COMMAND, command & !PCI_COMMAND_MEMORY);
    cfg.write32(off, u32::MAX);
    if wide {
        cfg.write32(off + 4, u32::MAX);
    }
    let mask_lo = cfg.read32(off) & !0xf;
    let mask_hi = if wide { cfg.read32(off + 4) } else { 0 };
    if wide {
        cfg.write32(off + 4, high);
    }
    cfg.write32(off, low);
    cfg.write32(PCI_COMMAND, command);
    let mask = (u64::from(mask_hi) << 32) | u64::from(mask_lo);
    if mask == 0 {
        0
    } else {
        (!mask).wrapping_add(1)
    }
}
