//! Apple Silicon hardware watchdog driver (`apple,t7000-wdt` / `apple,wdt`).
//!
//! Used on iPhone 6 (`n61`) for clean hardware reboot when PSCI is absent.
//! Register layout from Linux `drivers/watchdog/apple_wdt.c`:
//! - WD1 (normal SoC reset): `CUR_TIME = 0x10`, `BITE_TIME = 0x14`, `CTRL = 0x1c`
//! - `CTRL_RESET_EN = 1 << 2`

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;
use crate::{dtb, info, warn};

const WD1_CUR_TIME: usize = 0x10;
const WD1_BITE_TIME: usize = 0x14;
const WD1_CTRL: usize = 0x1c;

const CTRL_RESET_EN: u32 = 1 << 2;

// Linux arch/arm64/boot/dts/apple/t7001.dtsi uses these same compatibles.
// No distinct apple,t7001-wdt binding is confirmed; the WD1 layout is shared.
const COMPATIBLES: &[&str] = &["apple,t7000-wdt", "apple,wdt"];

static WDT: Once<MmioRegion> = Once::new();

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = COMPATIBLES
        .iter()
        .find_map(|compat| fdt.find_compatible(compat).next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-wdt: watchdog node has no reg");
        return;
    };
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-wdt: ioremap {:#x} failed", pa);
        return;
    };
    // Ensure WD1 reset is disarmed while running.
    regs.write32(WD1_CTRL, 0);
    let _ = WDT.set(regs);
    info!("apple-wdt: mapped at {:#x}", pa);
}

/// Triggers an immediate SoC hardware reset via WD1 if the Apple watchdog is present.
pub fn reboot() {
    let Some(&regs) = WDT.get() else { return };
    info!("apple-wdt: triggering hardware reboot");
    crate::console::flush();
    regs.write32(WD1_CTRL, 0);
    regs.write32(WD1_BITE_TIME, 1);
    regs.write32(WD1_CUR_TIME, 0);
    regs.write32(WD1_CTRL, CTRL_RESET_EN);
    // Wait for the hardware reset to fire.
    for _ in 0..10_000_000 {
        core::hint::spin_loop();
    }
}
