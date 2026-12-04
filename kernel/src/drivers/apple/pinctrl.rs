//! Apple T7000/A8 GPIO & Pinctrl driver (`apple,t7000-pinctrl` / `apple,pinctrl`).
//!
//! Each pin `n` has a 32-bit control register at `base + 4 * n`:
//! - bit 0: `DATA` (output level / input state)
//! - bits 3:1: `MODE` (`1` = output, `2..=6` = input with IRQ modes, `7` = input, IRQ off)
//! - bits 6:5: `PERIPH` (peripheral function; `0` = GPIO)
//! - bit 9: `INPUT_ENABLE`
//!
//! Matches Linux `pinctrl-apple-gpio.c`: direction changes also clear `PERIPH`, because iBoot may
//! leave a pin muxed to a peripheral, where writes to `DATA` never reach the pad and reads are 0.

use crate::dtb;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{info, warn};

const DATA_BIT: u32 = 1 << 0;
const MODE_MASK: u32 = 0x7 << 1;
const MODE_OUTPUT: u32 = 1 << 1;
const MODE_INPUT_IRQ_OFF: u32 = 7 << 1;
const PERIPH_MASK: u32 = 0x3 << 5;
const INPUT_ENABLE: u32 = 1 << 9;

struct Pinctrl {
    regs: MmioRegion,
    len: usize,
    lock: SpinLock<()>,
}

static PINCTRL: Once<Pinctrl> = Once::new();

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .find_compatible("apple,t7000-pinctrl")
        .next()
        .or_else(|| fdt.find_compatible("apple,pinctrl").next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-pinctrl: missing reg");
        return;
    };
    super::pmgr::enable_node_power(&node);
    let map_len = (len as usize).max(0x1000);
    let Ok(regs) = mm::ioremap(pa as usize, map_len) else {
        warn!("apple-pinctrl: ioremap {:#x} failed", pa);
        return;
    };
    let _ = PINCTRL.set(Pinctrl {
        regs,
        len: map_len,
        lock: SpinLock::new(()),
    });
    info!("apple-pinctrl: mapped at {:#x} ({:#x} bytes)", pa, map_len);
}

pub fn available() -> bool {
    PINCTRL.get().is_some()
}

/// Reads the current logic level of GPIO `pin`.
pub fn get_pin(pin: u32) -> bool {
    let Some(p) = PINCTRL.get() else {
        return false;
    };
    let off = (pin as usize) * 4;
    if off + 4 > p.len {
        return false;
    }
    (p.regs.read32(off) & DATA_BIT) != 0
}

/// Muxes `pin` to peripheral function `func` with its input buffer on (Linux
/// `apple_gpio_pinmux_set`). Returns the register before and after, for bring-up logs.
pub fn set_function(pin: u32, func: u32) -> Option<(u32, u32)> {
    let p = PINCTRL.get()?;
    let off = (pin as usize) * 4;
    if off + 4 > p.len {
        return None;
    }
    let _g = p.lock.lock();
    let before = p.regs.read32(off);
    let v = (before & !PERIPH_MASK) | ((func << 5) & PERIPH_MASK) | INPUT_ENABLE;
    p.regs.write32(off, v);
    Some((before, p.regs.read32(off)))
}

/// Configures GPIO `pin` as input with input buffer enabled.
pub fn set_input(pin: u32) {
    let Some(p) = PINCTRL.get() else { return };
    let off = (pin as usize) * 4;
    if off + 4 > p.len {
        return;
    }
    let _g = p.lock.lock();
    let v = (p.regs.read32(off) & !(PERIPH_MASK | MODE_MASK | DATA_BIT))
        | MODE_INPUT_IRQ_OFF
        | INPUT_ENABLE;
    p.regs.write32(off, v);
}

/// Configures GPIO `pin` as push-pull output at logic level `high`.
pub fn set_output(pin: u32, high: bool) {
    let Some(p) = PINCTRL.get() else { return };
    let off = (pin as usize) * 4;
    if off + 4 > p.len {
        return;
    }
    let _g = p.lock.lock();
    let mut v = (p.regs.read32(off) & !(PERIPH_MASK | MODE_MASK | DATA_BIT)) | MODE_OUTPUT;
    if high {
        v |= DATA_BIT;
    }
    p.regs.write32(off, v);
}
