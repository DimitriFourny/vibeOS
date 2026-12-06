//! Apple / PA Semi I2C0 master driver (`apple,t7000-i2c` / `apple,i2c`).
//!
//! Used on iPhone 6 (`n61`) to enable the Chestnut touch HV regulator (`0x27` reg `0x05` bit 4)
//! and the D2186 PMIC touch core regulator (`0x74` reg `0x0085` bit 1).
//!
//! Follows Linux `i2c-pasemi-core.c` / `i2c-pasemi-platform.c` (OrchardLinux 218ceb9c) for
//! the T7000, which matches the generic `apple,i2c` entry: legacy CTL flags, the divider from
//! the 24 MHz reference, polled completion. Bit positions come from there; an earlier version
//! had START and READ swapped, so no transaction ever reached a device.

use crate::dtb::{self, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Mutex, Once};
use crate::{info, time, warn};

const REG_MTXFIFO: usize = 0x00;
const REG_MRXFIFO: usize = 0x04;
const REG_SMSTA: usize = 0x14;
const REG_IMASK: usize = 0x18;
const REG_CTL: usize = 0x1c;
const REG_REV: usize = 0x28;

const MTXFIFO_START: u32 = 1 << 8;
const MTXFIFO_STOP: u32 = 1 << 9;
const MTXFIFO_READ: u32 = 1 << 10;

const MRXFIFO_EMPTY: u32 = 1 << 8;

const SMSTA_XIP: u32 = 1 << 28;
const SMSTA_XEN: u32 = 1 << 27;
const SMSTA_JMD: u32 = 1 << 25;
const SMSTA_JAM: u32 = 1 << 24;
const SMSTA_MTO: u32 = 1 << 23;
const SMSTA_MTA: u32 = 1 << 22;
const SMSTA_MTN: u32 = 1 << 21;
const SMSTA_MRNE: u32 = 1 << 19;
const SMSTA_MTE: u32 = 1 << 16;
const SMSTA_TOM: u32 = 1 << 6;
const SMSTA_XFER_CLEAR: u32 = SMSTA_XEN | SMSTA_MTO | SMSTA_MTN | SMSTA_TOM;

const CTL_EN: u32 = 1 << 11;
/// `PASEMI_CTL_LEGACY_FLAGS`: bits 10:8 (the FIFO resets of the older integrations).
const CTL_LEGACY_FLAGS: u32 = 0x7 << 8;
const CTL_CLK_M: u32 = 0xff;

// Linux arch/arm64/boot/dts/apple/t7001.dtsi also uses apple,t7000-i2c.
// No distinct apple,t7001-i2c binding is confirmed. Controller identities keep the
// existing I2C0/I2C1 API stable even if the DT node order changes.
struct Platform {
    compatible: &'static str,
    controllers: [u64; 2],
    ref_hz: u32,
}

const PLATFORMS: &[Platform] = &[
    Platform {
        compatible: "apple,t7000-i2c",
        controllers: [0x20a110000, 0x20a111000],
        ref_hz: 24_000_000,
    },
    Platform {
        compatible: "apple,i2c",
        controllers: [0x20a110000, 0x20a111000],
        ref_hz: 24_000_000,
    },
];

const BUS_HZ: u32 = 100_000;

/// The hardware's clock-stretching limit is 25 ms; Linux allows 100 ms.
const TIMEOUT_NS: u64 = 100_000_000;
const RX_DRAIN_MAX: usize = 256;

struct I2cBus {
    regs: MmioRegion,
    ctl: u32,
    rev: u32,
    /// SDA/SCL pin registers after muxing (for `log_state`).
    pins: [u32; 2],
    lock: Mutex<()>,
}

static I2C0: Once<I2cBus> = Once::new();
static I2C1: Once<I2cBus> = Once::new();

fn bus() -> Option<&'static I2cBus> {
    static WARNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    let b = I2C0.get();
    if b.is_none() && !WARNED.swap(true, core::sync::atomic::Ordering::Relaxed) {
        warn!("apple-i2c: transfer before I2C0 was set up");
    }
    b
}

fn init_controller(index: usize, name: &str) -> Option<I2cBus> {
    let fdt = dtb::get();
    let Some((node, platform)) = PLATFORMS.iter().find_map(|platform| {
        fdt.find_compatible(platform.compatible)
            .find(|node| {
                node.reg()
                    .next()
                    .is_some_and(|(pa, _)| pa == platform.controllers[index])
            })
            .map(|node| (node, platform))
    }) else {
        if index == 0 {
            warn!("apple-i2c: no I2C0 node");
        }
        return None;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-i2c: {} has no reg", name);
        return None;
    };
    if let Err(err) = super::pmgr::power_on(&node) {
        warn!("apple-i2c: {} power-on failed: {:?}", name, err);
        return None;
    }
    let pins = apply_pinmux(&node);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-i2c: {} ioremap {:#x} failed", name, pa);
        return None;
    };
    let rev = regs.read32(REG_REV);
    let ref_hz = node
        .prop_u32("clocks")
        .and_then(|ph| fdt.find_phandle(ph))
        .filter(|clock| clock.is_compatible("fixed-clock"))
        .and_then(|clock| clock.prop_u32("clock-frequency"))
        .unwrap_or(platform.ref_hz);
    let clk_div = ref_hz.div_ceil(16 * BUS_HZ) & CTL_CLK_M;
    let mut ctl = CTL_LEGACY_FLAGS | clk_div;
    if rev >= 6 {
        ctl |= CTL_EN;
    }
    regs.write32(REG_IMASK, 0);
    regs.write32(REG_CTL, ctl);
    info!(
        "apple-i2c: {} at {:#x} rev {} ctl {:#x}",
        name, pa, rev, ctl
    );
    Some(I2cBus {
        regs,
        ctl,
        rev,
        pins,
        lock: Mutex::new(()),
    })
}

pub fn init() {
    if let Some(b0) = init_controller(0, "I2C0") {
        let _ = I2C0.set(b0);
    }
    if let Some(b1) = init_controller(1, "I2C1") {
        // The SN2400 charger on this bus is probed by `sn2400`.
        let _ = I2C1.set(b1);
    }
}

/// Applies `pinctrl-0`: each `pinmux` cell is `function << 16 | pin` (Apple pinctrl binding).
/// iBoot may leave SDA/SCL as plain GPIOs, and then nothing reaches the bus.
fn apply_pinmux(node: &Node<'_>) -> [u32; 2] {
    let mut out = [0u32; 2];
    let fdt = dtb::get();
    let Some(ph) = node.prop_u32("pinctrl-0") else {
        return out;
    };
    let Some(pins) = fdt.find_phandle(ph).and_then(|n| n.prop("pinmux")) else {
        warn!("apple-i2c: pinctrl-0 {:#x} has no pinmux", ph);
        return out;
    };
    for (i, cell) in pins.as_chunks::<4>().0.iter().enumerate() {
        let v = u32::from_be_bytes(*cell);
        let (pin, func) = (v & 0xffff, v >> 16);
        match super::pinctrl::set_function(pin, func) {
            Some((before, after)) => {
                info!(
                    "apple-i2c: pin {} func {} {:#x}->{:#x}",
                    pin, func, before, after
                );
                if let Some(slot) = out.get_mut(i) {
                    *slot = after;
                }
            }
            None => warn!("apple-i2c: pin {} not muxed (no pinctrl)", pin),
        }
    }
    out
}

/// One line with the controller's state, for drivers whose logs come after boot scrolled.
pub fn log_state() {
    match I2C0.get() {
        Some(b) => info!(
            "apple-i2c: rev {} ctl {:#x}/{:#x} smsta {:#010x} pins {:#x} {:#x}",
            b.rev,
            b.ctl,
            b.regs.read32(REG_CTL),
            b.regs.read32(REG_SMSTA),
            b.pins[0],
            b.pins[1]
        ),
        None => warn!("apple-i2c: I2C0 not set up"),
    }
}

fn reset(bus: &I2cBus) {
    bus.regs.write32(REG_CTL, bus.ctl);
}

fn drain_rx(r: MmioRegion) {
    for _ in 0..RX_DRAIN_MAX {
        if r.read32(REG_MRXFIFO) & MRXFIFO_EMPTY != 0 {
            break;
        }
    }
}

/// Polls `SMSTA` until `done(status)` or the timeout; returns the last status read.
fn poll(r: MmioRegion, done: impl Fn(u32) -> bool) -> (bool, u32) {
    let deadline = time::now_ns() + TIMEOUT_NS;
    loop {
        let s = r.read32(REG_SMSTA);
        if done(s) {
            return (true, s);
        }
        if time::now_ns() >= deadline {
            return (false, s);
        }
        core::hint::spin_loop();
    }
}

/// `pasemi_begin_xfer` + `pasemi_smb_clear`.
fn begin(bus: &I2cBus) -> bool {
    let r = bus.regs;
    r.write32(REG_CTL, bus.ctl);
    r.write32(REG_SMSTA, SMSTA_XFER_CLEAR);
    r.write32(REG_IMASK, 0);
    let (idle, status) = poll(r, |s| s & (SMSTA_XIP | SMSTA_JAM) == 0);
    if !idle {
        warn!("apple-i2c: bus stuck, status {:#010x}", status);
        return false;
    }
    let bad = SMSTA_MRNE | SMSTA_JMD | SMSTA_MTO | SMSTA_TOM | SMSTA_MTN | SMSTA_MTA;
    if status & bad != 0 || status & SMSTA_MTE == 0 {
        reset(bus);
        if status & SMSTA_MRNE != 0 {
            drain_rx(r);
        }
    }
    r.write32(REG_SMSTA, status);
    true
}

/// `pasemi_smb_waitready` (polled). `Err` carries `SMSTA` for the log.
fn wait_ready(r: MmioRegion) -> Result<(), u32> {
    let (done, status) = poll(r, |s| s & SMSTA_XEN != 0);
    if !done || status & (SMSTA_TOM | SMSTA_MTO | SMSTA_MTA | SMSTA_MTN | SMSTA_XIP) != 0 {
        return Err(status);
    }
    r.write32(REG_SMSTA, SMSTA_XEN);
    Ok(())
}

fn fail(bus: &I2cBus, what: &str, addr: u8, status: u32) -> bool {
    warn!(
        "apple-i2c: {} {:#04x} failed, status {:#010x}",
        what, addr, status
    );
    reset(bus);
    false
}

/// Writes `data` bytes to 7-bit I2C `addr`, then STOP.
pub fn write(addr: u8, data: &[u8]) -> bool {
    let Some(bus) = bus() else { return false };
    write_on(bus, addr, data)
}

fn write_on(bus: &I2cBus, addr: u8, data: &[u8]) -> bool {
    let Some((last, head)) = data.split_last() else {
        return false;
    };
    let _g = bus.lock.lock();
    if !begin(bus) {
        return false;
    }
    let r = bus.regs;
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1));
    for &b in head {
        r.write32(REG_MTXFIFO, b as u32);
    }
    r.write32(REG_MTXFIFO, *last as u32 | MTXFIFO_STOP);
    match wait_ready(r) {
        Ok(()) => true,
        Err(s) => fail(bus, "write", addr, s),
    }
}

fn write_read_on(bus: &I2cBus, addr: u8, tx: &[u8], rx: &mut [u8]) -> bool {
    if tx.is_empty() || rx.is_empty() || rx.len() > 0xff {
        return false;
    }
    let _g = bus.lock.lock();
    if !begin(bus) {
        return false;
    }
    let r = bus.regs;
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1));
    for &b in tx {
        r.write32(REG_MTXFIFO, b as u32);
    }
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1) | 1);
    r.write32(REG_MTXFIFO, rx.len() as u32 | MTXFIFO_READ | MTXFIFO_STOP);
    if let Err(s) = wait_ready(r) {
        return fail(bus, "read", addr, s);
    }
    for slot in rx.iter_mut() {
        let v = r.read32(REG_MRXFIFO);
        if v & MRXFIFO_EMPTY != 0 {
            return fail(bus, "read (rx empty)", addr, r.read32(REG_SMSTA));
        }
        *slot = (v & 0xff) as u8;
    }
    true
}

fn read_reg8_on(bus: &I2cBus, addr: u8, reg: u8) -> Option<u8> {
    let mut b = [0u8; 1];
    write_read_on(bus, addr, &[reg], &mut b).then_some(b[0])
}

/// Writes `tx` (a register address) without STOP, then a repeated START reads `rx.len()` bytes.
pub fn write_read(addr: u8, tx: &[u8], rx: &mut [u8]) -> bool {
    let Some(bus) = bus() else { return false };
    write_read_on(bus, addr, tx, rx)
}

pub fn read_reg8(addr: u8, reg: u8) -> Option<u8> {
    let mut b = [0u8; 1];
    write_read(addr, &[reg], &mut b).then_some(b[0])
}

/// `read_reg8` on I2C1 (the SN2400 charger; the iPad Air 2's speaker amplifiers).
pub fn read_reg8_i2c1(addr: u8, reg: u8) -> Option<u8> {
    read_reg8_on(I2C1.get()?, addr, reg)
}

/// `write_reg8` on I2C1 (the SN2400 charger; the iPad Air 2's speaker amplifiers).
pub fn write_reg8_i2c1(addr: u8, reg: u8, val: u8) -> bool {
    I2C1.get()
        .is_some_and(|bus| write_on(bus, addr, &[reg, val]))
}

pub fn write_reg8(addr: u8, reg: u8, val: u8) -> bool {
    write(addr, &[reg, val])
}

pub fn read_reg16(addr: u8, reg: u16) -> Option<u8> {
    let mut b = [0u8; 1];
    write_read(addr, &reg.to_be_bytes(), &mut b).then_some(b[0])
}

pub fn write_reg16(addr: u8, reg: u16, val: u8) -> bool {
    let hi = (reg >> 8) as u8;
    let lo = (reg & 0xff) as u8;
    write(addr, &[hi, lo, val])
}
