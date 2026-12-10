//! Apple Silicon (T7000 / iPhone 6 `n61`, T7001 / iPad Air 2 `j81`) platform drivers.
//!
//! All drivers probe strictly via device-tree `compatible` strings and are no-ops on QEMU.

pub mod audio_probe;
pub mod ans;
pub mod backlight;
pub mod brcmfmac;
pub mod bt;
pub mod buttons;
pub mod cpufreq;
pub mod d2186_gpio;
pub mod dart;
pub mod display_pipe;
pub mod drv2604;
pub mod dwc2;
pub mod hdq;
pub mod i2c;
pub mod max98721;
pub mod mca;
pub mod mca_t7000;
pub mod nco;
pub mod pcie;
pub mod pinctrl;
pub mod pmgr;
pub mod pmic_rtc;
pub mod rng;
pub mod s5l_uart;
pub mod sio;
pub mod sn2400;
pub mod spi;
pub mod wdt;
pub mod z2;

/// Early Apple hardware bring-up (before `net` and `proc`):
/// PMGR power domains, CPUFreq boost, entropy source, watchdog, backlight, GPIO/pinctrl,
/// physical buttons, I2C0/I2C1, PMIC RTC, bq27540 HDQ fuel gauge, SN2400 charger monitor,
/// DRV2604 haptics, SPI2, USB DWC2 `usb0`, BCM4345 REG_ON/PERST prep, PCIe, and the read-only
/// audio probe.
pub fn init_early() {
    pmgr::init();
    cpufreq::init();
    rng::init();
    wdt::init();
    backlight::init();
    pinctrl::init();
    buttons::init();
    i2c::init();
    pmic_rtc::init();
    hdq::init();
    sn2400::init();
    drv2604::init();
    spi::init();
    dwc2::init();
    let wifi_requested = brcmfmac::requested();
    let wifi_powered = brcmfmac::prepare();
    if !wifi_requested || wifi_powered || crate::bootargs::value("pcie") == Some("on") {
        pcie::init();
    }
    audio_probe::init();
}

/// Late Apple hardware bring-up (after `proc` / `fs::init`, once `initrd` is mounted):
/// Apple Z2 touchscreen (loads `/lib/firmware/apple/n61-fwstart.z2fw` from initrd), SmartIO,
/// MCA/MCA2 PIO test tone (`audiotest`), ANS1 read-only scaffolding (`ans=ro`), BCM4345 Wi-Fi
/// firmware worker (`wifi=on`), and S5L UART + BCM4345B0 Bluetooth bring-up (`bt=on`).
/// Note: `display_pipe` page-flip (`pageflip=on`) probes earlier during `drivers::display::init()`.
pub fn init_late() {
    z2::init();
    sio::init();
    mca::init();
    mca_t7000::init();
    ans::init();
    brcmfmac::init_late();
    bt::init();
}
