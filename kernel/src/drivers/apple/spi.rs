//! Apple T7000 SPI2 PIO controller (`apple,t7000-spi`, `spi_v1 = true`, `legacy_status = true`).
//!
//! Matches the verified T7000 PIO transfer sequence:
//! - `CFG = 0x4018` -> `CTRL = RUN | TX_RESET | RX_RESET` -> `CFG = 0x4038` (PIOEN)
//! - FIFO fill levels read from `STATUS` (`0x008`): `TXFIFO = bits 10:6`, `RXFIFO = bits 15:11`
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
const REG_WORD_DELAY: usize = 0x038;
const REG_TXCNT: usize = 0x04c;

const CTRL_RUN: u32 = 1 << 0;
const CTRL_TX_RESET: u32 = 1 << 2;
const CTRL_RX_RESET: u32 = 1 << 3;
const CTRL_T8010_ENABLE: u32 = CTRL_RUN | CTRL_TX_RESET | CTRL_RX_RESET;

const CFG_T7000_BASE: u32 = 0x0000_4018;
const CFG_T8010_PIOEN: u32 = 1 << 5;

const PIN_KEEP_MOSI: u32 = 1 << 0;
const PIN_CS: u32 = 1 << 1;

const FIFO_DEPTH: usize = 16;
const SPI_INPUT_HZ: u32 = 60_000_000;

struct SpiCtrl {
    regs: MmioRegion,
    cs_gpio: u32,
    div: SpinLock<u32>,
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

    // Put CS high (deasserted, active-low) and place SPI2 in idle state.
    pinctrl::set_output(cs_gpio, true);
    regs.write32(REG_CTRL, 0);
    regs.write32(REG_PIN, PIN_KEEP_MOSI | PIN_CS);

    let div = (SPI_INPUT_HZ / 500_000).clamp(1, 0x7ff);
    let _ = SPI2.set(SpiCtrl {
        regs,
        cs_gpio,
        div: SpinLock::new(div),
        lock: SpinLock::new(()),
    });
    info!("apple-spi: SPI2 at {:#x}, cs-gpio {}, div {}", pa, cs_gpio, div);
}

pub fn available() -> bool {
    SPI2.get().is_some()
}

pub fn set_speed_hz(hz: u32) {
    let Some(spi) = SPI2.get() else { return };
    let div = (SPI_INPUT_HZ / hz.max(100_000)).clamp(1, 0x7ff);
    *spi.div.lock() = div;
}

/// Full-duplex T7000 legacy PIO SPI transfer with manual active-low CS.
pub fn transfer(tx: &[u8], rx: &mut [u8]) -> bool {
    let Some(spi) = SPI2.get() else { return false };
    let len = tx.len().max(rx.len());
    if len == 0 {
        return true;
    }
    let _g = spi.lock.lock();
    let r = spi.regs;
    let div = *spi.div.lock();

    // Assert active-low CS.
    pinctrl::set_output(spi.cs_gpio, false);

    // Exact `apple_spi_transfer_one_legacy_pio` sequence for `spi_v1 = true` (T7000).
    r.write32(REG_CTRL, 0);
    r.write32(REG_TXCNT, len as u32);
    r.write32(REG_RXCNT, len as u32);
    r.write32(REG_CLKDIV, div);
    r.write32(REG_WORD_DELAY, 0);
    let st0 = r.read32(REG_STATUS);
    r.write32(REG_STATUS, st0);
    r.write32(REG_CFG, CFG_T7000_BASE);
    r.write32(REG_CTRL, CTRL_T8010_ENABLE);
    r.write32(REG_CFG, CFG_T7000_BASE | CFG_T8010_PIOEN);

    let mut sent = 0usize;
    let mut received = 0usize;

    // Pre-fill up to FIFO_DEPTH bytes into TX FIFO (`spi_v1`).
    while sent < len && sent < FIFO_DEPTH {
        let b = tx.get(sent).copied().unwrap_or(0xff);
        r.write32(REG_TXDATA, b as u32);
        sent += 1;
    }

    let budget_ns = 500_000_000u64.saturating_add((len as u64).saturating_mul(40_000));
    let deadline = time::now_ns() + budget_ns;

    while received < len {
        let status = r.read32(REG_STATUS);
        let mut tx_level = ((status >> 6) & 0x1f) as usize;
        let mut rx_level = ((status >> 11) & 0x1f) as usize;

        if tx_level > FIFO_DEPTH || rx_level > FIFO_DEPTH || rx_level > sent - received {
            r.write32(REG_CTRL, 0);
            pinctrl::set_output(spi.cs_gpio, true);
            return false;
        }

        r.write32(REG_STATUS, status);

        while rx_level > 0 {
            let val = (r.read32(REG_RXDATA) & 0xff) as u8;
            if let Some(slot) = rx.get_mut(received) {
                *slot = val;
            }
            received += 1;
            rx_level -= 1;
        }

        while sent < len && tx_level < FIFO_DEPTH && sent - received < FIFO_DEPTH {
            let b = tx.get(sent).copied().unwrap_or(0xff);
            r.write32(REG_TXDATA, b as u32);
            sent += 1;
            tx_level += 1;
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
