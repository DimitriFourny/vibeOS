//! Apple / PA Semi I2C0 master driver (`apple,t7000-i2c` / `apple,i2c`).
//!
//! Used on iPhone 6 (`n61`) to enable the Chestnut touch HV regulator (`0x27` reg `0x05` bit 4)
//! and the D2186 PMIC touch core regulator (`0x74` reg `0x0085` bit 1).

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, time, warn};

const REG_MTXFIFO: usize = 0x00;
const REG_MRXFIFO: usize = 0x04;
const REG_SMSTA: usize = 0x14;
const REG_CTL: usize = 0x1c;

const MTXFIFO_READ: u32 = 1 << 8;
const MTXFIFO_STOP: u32 = 1 << 9;
const MTXFIFO_START: u32 = 1 << 10;

const MRXFIFO_EMPTY: u32 = 1 << 31;

const SMSTA_MTN: u32 = 1 << 21;
const SMSTA_XEN: u32 = 1 << 27;

const CTL_MTR: u32 = 1 << 9;
const CTL_MRR: u32 = 1 << 10;
const CTL_EN: u32 = 1 << 11;

struct I2cBus {
    regs: MmioRegion,
    lock: SpinLock<()>,
}

static I2C0: Once<I2cBus> = Once::new();

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_path("/soc/i2c@20a110000").or_else(|| {
        fdt.find_compatible("apple,t7000-i2c")
            .next()
            .or_else(|| fdt.find_compatible("apple,i2c").next())
    }) else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        return;
    };
    super::pmgr::enable_node_power(&node);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-i2c: ioremap {:#x} failed", pa);
        return;
    };
    let _ = I2C0.set(I2cBus {
        regs,
        lock: SpinLock::new(()),
    });
    info!("apple-i2c: I2C0 mapped at {:#x}", pa);
}

fn reset_fifos(r: MmioRegion) {
    let ctl = r.read32(REG_CTL);
    r.write32(REG_CTL, ctl | CTL_MTR | CTL_MRR | CTL_EN);
    r.write32(REG_SMSTA, 0xffff_ffff);
}

fn wait_done(r: MmioRegion) -> bool {
    let deadline = time::now_ns() + 20_000_000; // 20 ms
    while time::now_ns() < deadline {
        let sta = r.read32(REG_SMSTA);
        if (sta & SMSTA_XEN) != 0 {
            r.write32(REG_SMSTA, SMSTA_XEN);
            return (sta & SMSTA_MTN) == 0;
        }
        core::hint::spin_loop();
    }
    false
}

/// Writes `data` bytes to 7-bit I2C `addr`.
pub fn write(addr: u8, data: &[u8]) -> bool {
    let Some(bus) = I2C0.get() else { return false };
    let _g = bus.lock.lock();
    let r = bus.regs;
    reset_fifos(r);
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1));
    for (i, &b) in data.iter().enumerate() {
        let mut word = b as u32;
        if i + 1 == data.len() {
            word |= MTXFIFO_STOP;
        }
        r.write32(REG_MTXFIFO, word);
    }
    wait_done(r)
}

/// Writes `tx` (typically a 1- or 2-byte register address) then reads `rx.len()` bytes.
pub fn write_read(addr: u8, tx: &[u8], rx: &mut [u8]) -> bool {
    let Some(bus) = I2C0.get() else { return false };
    let _g = bus.lock.lock();
    let r = bus.regs;
    reset_fifos(r);
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1));
    for &b in tx {
        r.write32(REG_MTXFIFO, b as u32);
    }
    r.write32(REG_MTXFIFO, MTXFIFO_START | ((addr as u32) << 1) | 1);
    r.write32(REG_MTXFIFO, MTXFIFO_READ | MTXFIFO_STOP | (rx.len() as u32));
    if !wait_done(r) {
        return false;
    }
    for slot in rx.iter_mut() {
        let deadline = time::now_ns() + 5_000_000;
        loop {
            let v = r.read32(REG_MRXFIFO);
            if (v & MRXFIFO_EMPTY) == 0 {
                *slot = (v & 0xff) as u8;
                break;
            }
            if time::now_ns() >= deadline {
                return false;
            }
            core::hint::spin_loop();
        }
    }
    true
}

pub fn read_reg8(addr: u8, reg: u8) -> Option<u8> {
    let mut b = [0u8; 1];
    write_read(addr, &[reg], &mut b).then_some(b[0])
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
