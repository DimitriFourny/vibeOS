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

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Event, Once, SpinLock};
use crate::{bootargs, dtb, info, irq, warn};

const DATA_BIT: u32 = 1 << 0;
const MODE_MASK: u32 = 0x7 << 1;
const MODE_OUTPUT: u32 = 1 << 1;
const MODE_INPUT_IRQ_OFF: u32 = 7 << 1;
const PERIPH_MASK: u32 = 0x3 << 5;
const INPUT_ENABLE: u32 = 1 << 9;
/// Bits 18:16: the IRQ group a pin reports into.
const GROUP_SHIFT: u32 = 16;
const GROUP_MASK: u32 = 0x7 << GROUP_SHIFT;

/// Per-group pending/ack bitmaps: `IRQ_BASE + IRQ_GROUP_STRIDE * group + 4 * (pin / 32)`;
/// writing 1 to a bit clears it.
const IRQ_BASE: usize = 0x800;
const IRQ_GROUP_STRIDE: usize = 0x40;
/// The group field is 3 bits wide.
const MAX_GROUPS: usize = 8;
const MAX_IRQ_PINS: usize = 256;
/// Every pin reports into group 0 (as Linux does); the other groups' AIC lines stay quiet.
const PIN_GROUP: u32 = 0;

/// Edge sensitivity of a pin interrupt (the pending bit latches, so a short pulse is not lost).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrqMode {
    Rising,
    Falling,
    Both,
}

impl IrqMode {
    /// From the device tree's `IRQ_TYPE_*` flags (1 rising, 2 falling, 3 both); level types are
    /// not supported (they would need masking in the handler).
    pub fn from_dt_flags(flags: u32) -> Option<Self> {
        match flags & 0xf {
            1 => Some(Self::Rising),
            2 => Some(Self::Falling),
            3 => Some(Self::Both),
            _ => None,
        }
    }

    const fn mode_bits(self) -> u32 {
        match self {
            Self::Rising => 4 << 1,
            Self::Falling => 5 << 1,
            Self::Both => 6 << 1,
        }
    }
}

/// Register value that makes a pin a GPIO input reporting `mode` into `group`.
const fn irq_config(reg: u32, mode: u32, group: u32) -> u32 {
    (reg & !(PERIPH_MASK | MODE_MASK | DATA_BIT | GROUP_MASK))
        | INPUT_ENABLE
        | mode
        | ((group << GROUP_SHIFT) & GROUP_MASK)
}

const fn irq_reg_offset(group: usize, pin: usize) -> usize {
    IRQ_BASE + IRQ_GROUP_STRIDE * group + 4 * (pin / 32)
}

struct Pinctrl {
    regs: MmioRegion,
    len: usize,
    lock: SpinLock<()>,
    phandle: Option<u32>,
    npins: usize,
    /// Number of AIC group lines hooked up; 0 = no GPIO interrupts (callers poll).
    irq_groups: AtomicUsize,
}

/// Event signalled from the group handler for each pin that has a pending interrupt.
static PIN_EVENTS: [Once<&'static Event>; MAX_IRQ_PINS] = [const { Once::new() }; MAX_IRQ_PINS];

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
    if let Err(e) = super::pmgr::power_on(&node) {
        warn!("apple-pinctrl: power-on failed: {:?}", e);
        return;
    }
    let map_len = (len as usize).max(0x1000);
    let Ok(regs) = mm::ioremap(pa as usize, map_len) else {
        warn!("apple-pinctrl: ioremap {:#x} failed", pa);
        return;
    };
    let _ = PINCTRL.set(Pinctrl {
        regs,
        len: map_len,
        lock: SpinLock::new(()),
        phandle: node.phandle(),
        npins: (node.prop_u32("apple,npins").unwrap_or(0) as usize).min(MAX_IRQ_PINS),
        irq_groups: AtomicUsize::new(0),
    });
    info!("apple-pinctrl: mapped at {:#x} ({:#x} bytes)", pa, map_len);
    if let Some(p) = PINCTRL.get() {
        setup_irqs(p, &node);
    }
}

pub fn available() -> bool {
    PINCTRL.get().is_some()
}

/// True when pin interrupts work (the DT lists the group lines and `gpioirq=0` was not given).
pub fn irq_enabled() -> bool {
    PINCTRL.get().is_some_and(|p| p.irq_groups.load(Ordering::Acquire) > 0)
}

/// True if a `gpios`/`interrupts-extended` phandle names this controller (a missing phandle in
/// the DT is taken as a match).
pub fn is_this_controller(phandle: u32) -> bool {
    PINCTRL.get().is_some_and(|p| p.phandle.is_none_or(|h| h == phandle))
}

/// Hooks one AIC line per IRQ group. Left off (callers poll) without `interrupts`, with
/// `gpioirq=0`, or if the pending registers do not fit the mapping.
fn setup_irqs(p: &Pinctrl, node: &dtb::Node) {
    if bootargs::value("gpioirq") == Some("0") {
        info!("apple-pinctrl: gpioirq=0, pin interrupts off (clients poll)");
        return;
    }
    let specs: Vec<_> = node.interrupts().take(MAX_GROUPS).collect();
    if specs.is_empty() || p.npins == 0 {
        info!("apple-pinctrl: no interrupts in the device tree (clients poll)");
        return;
    }
    if irq_reg_offset(specs.len() - 1, p.npins - 1) + 4 > p.len {
        warn!("apple-pinctrl: pending registers outside the mapping (clients poll)");
        return;
    }
    // Drop whatever iBoot left pending before the first line is enabled.
    for g in 0..specs.len() {
        for w in 0..p.npins.div_ceil(32) {
            p.regs.write32(irq_reg_offset(g, w * 32), 0xffff_ffff);
        }
    }
    let mut hooked = 0;
    for (g, spec) in specs.iter().enumerate() {
        if irq::register_spec(*spec, group_irq, g).is_ok() {
            hooked += 1;
        }
    }
    if hooked == specs.len() {
        p.irq_groups.store(hooked, Ordering::Release);
        info!("apple-pinctrl: {} IRQ groups, {} pins", hooked, p.npins);
    } else {
        warn!("apple-pinctrl: only {}/{} IRQ lines hooked (clients poll)", hooked, specs.len());
    }
}

/// AIC handler of one group: ack what is pending and signal each pin's event; no other work.
fn group_irq(_intid: u32, group: usize) {
    let Some(p) = PINCTRL.get() else { return };
    for w in 0..p.npins.div_ceil(32) {
        let off = irq_reg_offset(group, w * 32);
        let mut pending = p.regs.read32(off);
        if pending == 0 {
            continue;
        }
        p.regs.write32(off, pending);
        while pending != 0 {
            let pin = w * 32 + pending.trailing_zeros() as usize;
            pending &= pending - 1;
            if let Some(ev) = PIN_EVENTS.get(pin).and_then(Once::get) {
                ev.set();
            }
        }
    }
}

/// Makes `pin` an input whose `mode` edges signal `ev` (manual-reset: the waiter resets it,
/// then re-reads the pin level, so an edge during processing is never lost). Returns false when
/// interrupts are unavailable or the pin/event is unusable: the caller then polls.
pub fn request_irq(pin: u32, mode: IrqMode, ev: &'static Event) -> bool {
    let Some(p) = PINCTRL.get() else { return false };
    let pin = pin as usize;
    let off = pin * 4;
    if p.irq_groups.load(Ordering::Acquire) == 0 || pin >= p.npins || off + 4 > p.len {
        return false;
    }
    let Some(slot) = PIN_EVENTS.get(pin) else {
        return false;
    };
    // Another event already owns the pin (the same one again is fine).
    if slot.set(ev).is_err() && !slot.get().is_some_and(|e| core::ptr::eq(*e, ev)) {
        return false;
    }
    let _g = p.lock.lock();
    let v = p.regs.read32(off);
    // Interrupts off first, so the stale-edge ack below cannot race a new edge into the old mode.
    p.regs.write32(off, irq_config(v, MODE_INPUT_IRQ_OFF, PIN_GROUP));
    p.regs.write32(irq_reg_offset(PIN_GROUP as usize, pin), 1 << (pin % 32));
    p.regs.write32(off, irq_config(v, mode.mode_bits(), PIN_GROUP));
    true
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

crate::ktest!(
    fn apple_pinctrl_irq_register_fields() {
        assert_eq!(irq_reg_offset(0, 0), 0x800);
        assert_eq!(irq_reg_offset(0, 33), 0x804);
        assert_eq!(irq_reg_offset(2, 3), 0x880);
        assert_eq!(IrqMode::from_dt_flags(2), Some(IrqMode::Falling));
        assert_eq!(IrqMode::from_dt_flags(4), None);
        // Falling edge, group 3, from a pin muxed to a peripheral with DATA set.
        let v = irq_config(0x1 | (2 << 5), IrqMode::Falling.mode_bits(), 3);
        assert_eq!(v, INPUT_ENABLE | (5 << 1) | (3 << 16));
    }
);
