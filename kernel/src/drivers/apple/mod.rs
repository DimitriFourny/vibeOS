//! Apple Silicon (T7000 / iPhone 6 `n61`) platform drivers.
//!
//! All drivers probe strictly via device-tree `compatible` strings and are no-ops on QEMU.

pub mod backlight;
pub mod buttons;
pub mod cpufreq;
pub mod dart;
pub mod dwc2;
pub mod i2c;
pub mod pcie;
pub mod pinctrl;
pub mod pmgr;
pub mod rng;
pub mod spi;
pub mod wdt;
pub mod z2;

/// Early Apple hardware bring-up (before `net` and `proc`):
/// PMGR power domains, CPUFreq boost, entropy source, watchdog, backlight, GPIO/pinctrl,
/// physical buttons, I2C0/I2C1, SPI2, and USB DWC2 `usb0`.
pub fn init_early() {
    pmgr::init();
    cpufreq::init();
    rng::init();
    wdt::init();
    backlight::init();
    pinctrl::init();
    buttons::init();
    i2c::init();
    spi::init();
    dwc2::init();
    pcie::init();
}

/// Late Apple hardware bring-up (after `proc` / `fs::init`, once `initrd` is mounted):
/// Apple Z2 touchscreen (loads `/lib/firmware/apple/n61-fwstart.z2fw` from initrd).
pub fn init_late() {
    z2::init();
}
