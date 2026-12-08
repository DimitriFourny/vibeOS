//! Output-only D2186 PMIC GPIO hook for WLAN power.
//!
//! Register facts are intentionally not guessed. OrchardLinux at the board DT's pinned
//! source revision does not contain a D2186 PMIC GPIO driver, so WLAN power remains disabled.

use crate::{dtb, warn};

/// Requests the n61 WLAN regulator state. Returns false until the PMIC GPIO register map is known.
pub fn set_wlan_vdd(_enabled: bool) -> bool {
    let fdt = dtb::get();
    let controller = fdt.find_compatible("apple,d2186-pmic-gpio").next();
    let pin = fdt
        .find_path("/regulator-wlan-vdd")
        .and_then(|n| n.prop("gpio"))
        .and_then(|p| p.get(4..8))
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    warn!(
        "brcmfmac: TODO REG_ON: D2186 PMIC GPIO register source unavailable (controller={}, wlan pin={:?}); no PMIC write attempted",
        controller.is_some(),
        pin
    );
    false
}
