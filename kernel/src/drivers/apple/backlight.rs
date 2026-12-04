//! Apple DWI 2-wire display backlight driver (`apple,t7000-dwi-bl` / `apple,dwi-bl`).
//!
//! Register layout from Linux `drivers/video/backlight/apple_dwi_bl.c`:
//! - `0x00` `DWI_BL_CTL`: write `SEND1 | SEND2 | SEND3 | LE_DATA` (`0x71`) to flush command
//! - `0x04` `DWI_BL_CMD`: `(0xa << 28) | (brightness & 0x7ff)` (0..=2047)

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, warn};

const DWI_BL_CTL: usize = 0x00;
const DWI_BL_CMD: usize = 0x04;

const DWI_BL_CTL_SEND1: u32 = 1 << 0;
const DWI_BL_CTL_SEND2: u32 = 1 << 4;
const DWI_BL_CTL_SEND3: u32 = 1 << 5;
const DWI_BL_CTL_LE_DATA: u32 = 1 << 6;
const DWI_BL_CTL_SEND: u32 = DWI_BL_CTL_SEND1 | DWI_BL_CTL_SEND2 | DWI_BL_CTL_SEND3 | DWI_BL_CTL_LE_DATA;

const DWI_BL_CMD_SET_BRIGHTNESS: u32 = 0xa << 28;
pub const MAX_BRIGHTNESS: u32 = 2047;
const MIN_AWAKE_BRIGHTNESS: u32 = 120;
const DEFAULT_BRIGHTNESS: u32 = 1400;

struct Backlight {
    regs: MmioRegion,
    lock: SpinLock<()>,
}

static BL: Once<Backlight> = Once::new();
static LEVEL: AtomicU32 = AtomicU32::new(DEFAULT_BRIGHTNESS);
static SLEEPING: AtomicBool = AtomicBool::new(false);

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .find_compatible("apple,t7000-dwi-bl")
        .next()
        .or_else(|| fdt.find_compatible("apple,dwi-bl").next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-bl: backlight node has no reg");
        return;
    };
    super::pmgr::enable_node_power(&node);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-bl: ioremap {:#x} failed", pa);
        return;
    };
    let cur = regs.read32(DWI_BL_CMD) & MAX_BRIGHTNESS;
    let initial = if cur >= MIN_AWAKE_BRIGHTNESS {
        cur
    } else {
        DEFAULT_BRIGHTNESS
    };
    LEVEL.store(initial, Ordering::Relaxed);
    let _ = BL.set(Backlight {
        regs,
        lock: SpinLock::new(()),
    });
    info!("apple-bl: DWI backlight at {:#x} (initial level {})", pa, initial);
}

pub fn available() -> bool {
    BL.get().is_some()
}

fn write_hw(level: u32) {
    let Some(bl) = BL.get() else { return };
    let v = level.min(MAX_BRIGHTNESS);
    let _g = bl.lock.lock();
    bl.regs.write32(DWI_BL_CMD, DWI_BL_CMD_SET_BRIGHTNESS | v);
    bl.regs.write32(DWI_BL_CTL, DWI_BL_CTL_SEND);
}

/// Sets backlight brightness (`0..=2047`). Non-zero wakes the screen if sleeping.
pub fn set_brightness(level: u32) {
    let v = level.min(MAX_BRIGHTNESS);
    if v == 0 {
        SLEEPING.store(true, Ordering::Relaxed);
    } else {
        LEVEL.store(v, Ordering::Relaxed);
        SLEEPING.store(false, Ordering::Relaxed);
    }
    write_hw(v);
}

/// Steps brightness by `delta`, keeping the screen readable (`MIN_AWAKE_BRIGHTNESS..=MAX_BRIGHTNESS`).
pub fn step_brightness(delta: i32) {
    if !available() {
        return;
    }
    let cur = LEVEL.load(Ordering::Relaxed) as i32;
    let next = (cur + delta).clamp(MIN_AWAKE_BRIGHTNESS as i32, MAX_BRIGHTNESS as i32) as u32;
    set_brightness(next);
    info!("apple-bl: brightness -> {}/{}", next, MAX_BRIGHTNESS);
}

/// Toggles display sleep (backlight off / restored to saved level).
pub fn toggle_sleep() {
    if !available() {
        return;
    }
    let was_sleeping = SLEEPING.fetch_xor(true, Ordering::AcqRel);
    if was_sleeping {
        let lvl = LEVEL.load(Ordering::Relaxed).max(MIN_AWAKE_BRIGHTNESS);
        write_hw(lvl);
        info!("apple-bl: wake (level {})", lvl);
    } else {
        write_hw(0);
        info!("apple-bl: sleep (backlight off)");
    }
}
