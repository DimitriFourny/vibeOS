//! Apple T7000 SPI2 PIO controller (`apple,t7000-spi`, `spi_v1 = true`, `legacy_status = true`).
//!
//! Matches the verified T7000 PIO transfer sequence:
//! - `CFG = 0x4018` -> `CTRL = RUN | TX_RESET | RX_RESET` -> `CFG = 0x4038` (PIOEN)
//! - FIFO fill levels read from `STATUS` (`0x008`): `TXFIFO = bits 10:6`, `RXFIFO = bits 15:11`
//! - Manual active-low Chip Select via GPIO185 (`pinctrl::set_output`)

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use super::pinctrl;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Mutex, Once, SpinLock};
use crate::{dtb, info, sched, time, warn};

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
    /// Sleeping lock: a transfer sleeps through the chip-select delays below.
    lock: Mutex<()>,
    /// Chip-select setup, hold and inactive times in µs (Linux `spi_device` cs_* delays).
    cs_setup_us: AtomicU32,
    cs_hold_us: AtomicU32,
    cs_inactive_us: AtomicU32,
}

static SPI2: Once<SpiCtrl> = Once::new();

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn is_enabled(node: &dtb::Node<'_>) -> bool {
    node.prop_str("status")
        .is_none_or(|s| s == "okay" || s == "ok")
}

fn has_touchscreen_child(node: &dtb::Node<'_>) -> bool {
    node.children().any(|child| {
        is_enabled(&child)
            && (child.is_compatible("apple,n61-touchscreen")
                || child.is_compatible("apple,z2-multitouch")
                || child.name().starts_with("touchscreen"))
    })
}

fn find_touch_spi<'a>(fdt: &'a vibe_fdt::Fdt<'a>) -> Option<dtb::Node<'a>> {
    let mut fallback = None;
    for node in fdt
        .find_compatible("apple,t7000-spi")
        .chain(fdt.find_compatible("apple,spi"))
        .filter(is_enabled)
    {
        if has_touchscreen_child(&node) {
            return Some(node);
        }
        if fallback.is_none() {
            fallback = Some(node);
        }
    }
    fallback
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = find_touch_spi(fdt) else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    if let Err(err) = super::pmgr::power_on(&node) {
        warn!("apple-spi: power-on failed: {:?}", err);
        return;
    }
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
        lock: Mutex::new(()),
        cs_setup_us: AtomicU32::new(0),
        cs_hold_us: AtomicU32::new(0),
        cs_inactive_us: AtomicU32::new(0),
    });
    info!(
        "apple-spi: {} at {:#x}, cs-gpio {}, div {}",
        node.name(),
        pa,
        cs_gpio,
        div
    );
}

pub fn available() -> bool {
    SPI2.get().is_some()
}

pub fn set_speed_hz(hz: u32) {
    let Some(spi) = SPI2.get() else { return };
    let div = (SPI_INPUT_HZ / hz.max(100_000)).clamp(1, 0x7ff);
    *spi.div.lock() = div;
}

/// Sets the chip-select setup, hold and inactive times (µs) used by every later transfer.
pub fn set_cs_delays_us(setup: u32, hold: u32, inactive: u32) {
    let Some(spi) = SPI2.get() else { return };
    spi.cs_setup_us.store(setup, Ordering::Relaxed);
    spi.cs_hold_us.store(hold, Ordering::Relaxed);
    spi.cs_inactive_us.store(inactive, Ordering::Relaxed);
}

fn sleep_us(us: u32) {
    if us != 0 {
        sched::sleep(Duration::from_micros(us as u64));
    }
}

/// Full-duplex T7000 legacy PIO SPI transfer with manual active-low CS. Thread context only:
/// it sleeps through the chip-select delays.
pub fn transfer(tx: &[u8], rx: &mut [u8]) -> bool {
    let Some(spi) = SPI2.get() else { return false };
    let len = tx.len().max(rx.len());
    if len == 0 {
        return true;
    }
    let _g = spi.lock.lock();

    pinctrl::set_output(spi.cs_gpio, false);
    sleep_us(spi.cs_setup_us.load(Ordering::Relaxed));
    let ok = pio(spi, tx, rx, len);
    sleep_us(spi.cs_hold_us.load(Ordering::Relaxed));
    pinctrl::set_output(spi.cs_gpio, true);
    sleep_us(spi.cs_inactive_us.load(Ordering::Relaxed));
    ok
}

/// Exact `apple_spi_transfer_one_legacy_pio` sequence for `spi_v1 = true` (T7000).
fn pio(spi: &SpiCtrl, tx: &[u8], rx: &mut [u8], len: usize) -> bool {
    let r = spi.regs;
    let div = *spi.div.lock();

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
            return false;
        }
    }

    r.write32(REG_CTRL, 0);
    true
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_spi_prefers_touchscreen_controller() {
        use vibe_fdt::tree::{Tree, cells};

        let mut tree = Tree::new();
        let spi1 = tree.root.child_or_insert("spi@20a084000");
        spi1.set_prop("compatible", b"apple,t7000-spi\0");
        spi1.set_prop("reg", &cells(&[0x2, 0x0a08_4000, 0x0, 0x4000]));
        spi1.set_prop("cs-gpios", &cells(&[0x10, 15, 1]));
        spi1.set_prop("status", b"okay\0");
        let codec = spi1.child_or_insert("audio-codec@0");
        codec.set_prop("compatible", b"cirrus,cs42l67\0");
        codec.set_prop("status", b"okay\0");

        let spi2 = tree.root.child_or_insert("spi@20a088000");
        spi2.set_prop("compatible", b"apple,t7000-spi\0");
        spi2.set_prop("reg", &cells(&[0x2, 0x0a08_8000, 0x0, 0x4000]));
        spi2.set_prop("cs-gpios", &cells(&[0x10, 185, 1]));
        spi2.set_prop("status", b"okay\0");
        let touch = spi2.child_or_insert("touchscreen@0");
        touch.set_prop("compatible", b"apple,n61-touchscreen\0");
        touch.set_prop("status", b"okay\0");

        let blob = tree.to_blob();
        let fdt = vibe_fdt::Fdt::new(&blob).unwrap();
        let chosen = find_touch_spi(&fdt).expect("touch SPI selected");
        assert_eq!(chosen.name(), "spi@20a088000");
        assert_eq!(chosen.reg().next(), Some((0x2_0a08_8000, 0x4000)));
        assert_eq!(chosen.prop("cs-gpios").and_then(|p| be32(p, 4)), Some(185));
    }
);
