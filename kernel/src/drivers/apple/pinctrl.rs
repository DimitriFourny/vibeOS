//! Apple T7000/A8 GPIO & Pinctrl driver (`apple,t7000-pinctrl` / `apple,pinctrl`).
//!
//! Each pin `n` has a 32-bit control register at `base + 4 * n`:
//! - bit 0: `DATA` (output level / input state)
//! - bits 3:1: `MODE` (`0` = input, `1` = output, `2..=6` = IRQ modes, `7` = disabled)
//! - bit 9: `INPUT_ENABLE`

use crate::dtb;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{info, warn};

const DATA_BIT: u32 = 1 << 0;
const MODE_MASK: u32 = 0x7 << 1;
const MODE_INPUT: u32 = 0 << 1;
const MODE_OUTPUT: u32 = 1 << 1;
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

/// Configures GPIO `pin` as input with input buffer enabled.
pub fn set_input(pin: u32) {
    let Some(p) = PINCTRL.get() else { return };
    let off = (pin as usize) * 4;
    if off + 4 > p.len {
        return;
    }
    let _g = p.lock.lock();
    let v = (p.regs.read32(off) & !MODE_MASK) | MODE_INPUT | INPUT_ENABLE;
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
    let mut v = (p.regs.read32(off) & !(MODE_MASK | DATA_BIT)) | MODE_OUTPUT;
    if high {
        v |= DATA_BIT;
    }
    p.regs.write32(off, v);
}
