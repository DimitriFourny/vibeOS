//! Apple T7000 SPI2 PIO controller (`apple,t7000-spi` / `apple,spi`).
//!
//! Configured for iPhone 6 (`n61`) touchscreen bring-up:
//! - Mode 0, 8-bit words, 500 kHz (`CLKDIV = 60 MHz / 500 kHz = 120`)
//! - T7000 word-size encoding: `CFG = 0x4018` -> `0x4038` (PIO enabled)
//! - Manual active-low Chip Select via GPIO185 (`pinctrl::set_output`)

use super::pinctrl;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, time, warn};

const REG_CTRL: usize = 0x000;
const REG_CFG: usize = 0x004;
const REG_STATUS: usize = 0x008;
const REG_PIN: usize = 0x00c;
const REG_TXDATA: usize = 0x010;
const REG_RXDATA: usize = 0x020;
const REG_CLKDIV: usize = 0x030;
const REG_RXCNT: usize = 0x034;
const REG_TXCNT: usize = 0x04c;
const REG_FIFOSTAT: usize = 0x10c;

const CTRL_RUN: u32 = 1 << 0;
const CTRL_TX_RESET: u32 = 1 << 2;
const CTRL_RX_RESET: u32 = 1 << 3;

const CFG_T7000_BASE: u32 = 0x4018;
const CFG_T7000_PIO: u32 = 0x4038;

const PIN_KEEP_MOSI: u32 = 1 << 0;
const PIN_CS: u32 = 1 << 1;

const FIFOSTAT_TX_FULL: u32 = 1 << 4;
const FIFOSTAT_RX_EMPTY: u32 = 1 << 20;

const SPI_INPUT_HZ: u32 = 60_000_000;

struct SpiCtrl {
    regs: MmioRegion,
    cs_gpio: u32,
    lock: SpinLock<()>,
}

static SPI2: Once<SpiCtrl> = Once::new();

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .find_compatible("apple,t7000-spi")
        .chain(fdt.find_compatible("apple,spi"))
        .find(|n| {
            n.prop_str("status")
                .is_none_or(|s| s == "okay" || s == "ok")
        })
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    super::pmgr::enable_node_power(&node);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x4000)) else {
        warn!("apple-spi: ioremap {:#x} failed", pa);
        return;
    };
    let cs_gpio = node
        .prop("cs-gpios")
        .and_then(|p| be32(p, 4))
        .unwrap_or(185);

    // Put CS high (deasserted, active-low) and initialize SPI controller in T7000 PIO mode.
    pinctrl::set_output(cs_gpio, true);
    regs.write32(REG_CTRL, CTRL_TX_RESET | CTRL_RX_RESET);
    regs.write32(REG_CFG, CFG_T7000_BASE);
    regs.write32(REG_PIN, PIN_KEEP_MOSI | PIN_CS);
    regs.write32(REG_CLKDIV, (SPI_INPUT_HZ / 500_000).max(2));
    regs.write32(REG_CFG, CFG_T7000_PIO);

    let _ = SPI2.set(SpiCtrl {
        regs,
        cs_gpio,
        lock: SpinLock::new(()),
    });
    info!("apple-spi: SPI2 at {:#x}, cs-gpio {}", pa, cs_gpio);
}

pub fn available() -> bool {
    SPI2.get().is_some()
}

pub fn set_speed_hz(hz: u32) {
    let Some(spi) = SPI2.get() else { return };
    let _g = spi.lock.lock();
    let div = (SPI_INPUT_HZ / hz.max(100_000)).clamp(2, 0x7ff);
    spi.regs.write32(REG_CLKDIV, div);
}

/// Full-duplex PIO SPI transfer with automatic active-low CS assertion/deassertion.
pub fn transfer(tx: &[u8], rx: &mut [u8]) -> bool {
    let Some(spi) = SPI2.get() else { return false };
    let len = tx.len().max(rx.len());
    if len == 0 {
        return true;
    }
    let _g = spi.lock.lock();
    let r = spi.regs;

    // Reset FIFOs and assert CS (active-low).
    r.write32(REG_CTRL, CTRL_TX_RESET | CTRL_RX_RESET);
    r.write32(REG_STATUS, 0xffff_ffff);
    pinctrl::set_output(spi.cs_gpio, false);

    r.write32(REG_TXCNT, len as u32);
    r.write32(REG_RXCNT, len as u32);
    r.write32(REG_CTRL, CTRL_RUN);

    let mut tx_i = 0usize;
    let mut rx_i = 0usize;
    // Scale timeout with transfer length (at 500 kHz, 65 KiB takes ~1.05 s).
    let budget_ns = 250_000_000u64.saturating_add((len as u64).saturating_mul(40_000));
    let deadline = time::now_ns() + budget_ns;

    while rx_i < len {
        let stat = r.read32(REG_FIFOSTAT);
        if tx_i < len && (stat & FIFOSTAT_TX_FULL) == 0 {
            let b = tx.get(tx_i).copied().unwrap_or(0);
            r.write32(REG_TXDATA, b as u32);
            tx_i += 1;
        }
        if (stat & FIFOSTAT_RX_EMPTY) == 0 {
            let b = (r.read32(REG_RXDATA) & 0xff) as u8;
            if let Some(slot) = rx.get_mut(rx_i) {
                *slot = b;
            }
            rx_i += 1;
        }
        if time::now_ns() >= deadline {
            r.write32(REG_CTRL, 0);
            pinctrl::set_output(spi.cs_gpio, true);
            return false;
        }
    }

    r.write32(REG_CTRL, 0);
    pinctrl::set_output(spi.cs_gpio, true);
    true
}
