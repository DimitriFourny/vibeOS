// Ported from OrchardLinux drivers/clk/clk-apple-nco.c (Copyright (C) The Asahi Linux
// Contributors; GPL-2.0-only OR MIT), used under the MIT terms.

//! Numerically controlled oscillator (`apple,t7001-nco`, the A8X variant of Apple's NCO block).
//!
//! Only the T7001 path of the Linux driver is kept: five channels 0x1000 apart, enable bit 12,
//! input zero and accumulator mode selected through CTRL. The reference clock is read from the
//! device tree (`clocks` -> a fixed clock's `clock-frequency`), never hard-coded.
//!
//! Theory of operation (from the Linux driver): an output cycle takes `DIV / 2` or
//! `(DIV + 1) / 2` input cycles, chosen by the top bit of a 32-bit phase accumulator that is
//! stepped by `INC1` or `INC2` each output cycle. The coarse part of `DIV` is not binary: the
//! hardware counts it in an 11-bit Galois LFSR, so it is programmed as an LFSR state.

use crate::dtb::Node;
use crate::mm::{self, mmio::MmioRegion};
use crate::warn;

const CHANNEL_STRIDE: usize = 0x1000;
/// Bytes of registers per channel (CTRL, DIV, INC1, INC2, ACCINIT).
const CHANNEL_REGSIZE: usize = 20;

const REG_CTRL: usize = 0;
const REG_DIV: usize = 4;
const REG_INC1: usize = 8;
const REG_INC2: usize = 12;
const REG_ACCINIT: usize = 16;

/// T8010 and T7001 share these: enable bit 12, mode bits in CTRL.
const CTRL_ENABLE: u32 = 1 << 12;
const CTRL_SET: u32 = 1 << 31;
const CTRL_CLEAR: u32 = 1 << 24 | 1 << 29;

const DIV_FINE_MASK: u32 = 0b11;
const DIV_COARSE_SHIFT: u32 = 2;

const LFSR_POLY: u32 = 0xa01;
const LFSR_INIT: u32 = 0x7ff;
const LFSR_LEN: u32 = 11;
const LFSR_TBLSIZE: u32 = 1 << LFSR_LEN;
/// The smallest attainable coarse divisor.
const COARSE_DIV_OFFSET: u32 = 2;

/// Why an NCO operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No such channel in the register window.
    BadChannel,
    /// The rate cannot be derived from the reference clock.
    BadRate,
}

/// One NCO block; its channels are clocks derived from one reference.
pub struct Nco {
    regs: MmioRegion,
    channels: usize,
    parent_hz: u32,
}

/// What `set_rate` programmed, for the log.
#[derive(Debug, Clone, Copy)]
pub struct Programmed {
    pub div: u32,
    pub inc1: u32,
    pub inc2: u32,
}

/// Coarse-divisor translation of the Linux `fwd` table: the LFSR state after `LFSR_PERIOD -
/// index + 1` steps (index 0 is special-cased to 0). Computed on demand: 2047 steps at most,
/// once per rate change, instead of keeping an 8 KiB table.
fn lfsr_code(index: u32) -> u32 {
    if index == 0 {
        return 0;
    }
    let steps = LFSR_TBLSIZE - index;
    let mut state = LFSR_INIT;
    for _ in 0..steps {
        state = if state & 1 != 0 {
            (state >> 1) ^ (LFSR_POLY >> 1)
        } else {
            state >> 1
        };
    }
    state
}

fn div_out_of_range(div: u32) -> bool {
    let coarse = div / 4;
    !(COARSE_DIV_OFFSET..COARSE_DIV_OFFSET + LFSR_TBLSIZE).contains(&coarse)
}

impl Nco {
    /// Maps the NCO described by `node` (`apple,t7001-nco`) and reads its reference rate.
    pub fn from_node(node: &Node<'_>) -> Option<Nco> {
        let (pa, len) = node.reg().next()?;
        let len = len as usize;
        if len < CHANNEL_REGSIZE {
            return None;
        }
        // `clocks = <&nco_clkref>`: a fixed clock without clock cells.
        let clk_ph = node.prop_u32("clocks")?;
        let clk = crate::dtb::get().find_phandle(clk_ph)?;
        let parent_hz = clk.prop_u32("clock-frequency").filter(|&hz| hz != 0);
        let Some(parent_hz) = parent_hz else {
            warn!("apple-nco: reference clock has no rate");
            return None;
        };
        let regs = match mm::ioremap(pa as usize, len) {
            Ok(r) => r,
            Err(_) => {
                warn!("apple-nco: ioremap {:#x} failed", pa);
                return None;
            }
        };
        Some(Nco {
            regs,
            channels: (len - CHANNEL_REGSIZE) / CHANNEL_STRIDE + 1,
            parent_hz,
        })
    }

    pub fn parent_hz(&self) -> u32 {
        self.parent_hz
    }

    fn reg(&self, channel: usize, off: usize) -> Result<usize, Error> {
        if channel >= self.channels {
            return Err(Error::BadChannel);
        }
        Ok(channel * CHANNEL_STRIDE + off)
    }

    pub fn is_enabled(&self, channel: usize) -> bool {
        self.reg(channel, REG_CTRL)
            .is_ok_and(|o| self.regs.read32(o) & CTRL_ENABLE != 0)
    }

    pub fn enable(&self, channel: usize) {
        if let Ok(o) = self.reg(channel, REG_CTRL) {
            self.regs.write32(o, self.regs.read32(o) | CTRL_ENABLE);
        }
    }

    pub fn disable(&self, channel: usize) {
        if let Ok(o) = self.reg(channel, REG_CTRL) {
            self.regs.write32(o, self.regs.read32(o) & !CTRL_ENABLE);
        }
    }

    /// `applnco_set_rate`: programs the channel to `rate_hz` (an exact ratio of the reference
    /// over the long term). The channel is disabled while it is written and re-enabled if it
    /// was running.
    pub fn set_rate(&self, channel: usize, rate_hz: u32) -> Result<Programmed, Error> {
        let ctrl = self.reg(channel, REG_CTRL)?;
        if rate_hz == 0 {
            return Err(Error::BadRate);
        }
        let parent = self.parent_hz as u64;
        let div = (2 * parent / rate_hz as u64) as u32;
        let inc1 = (2 * parent - div as u64 * rate_hz as u64) as u32;
        // Wraps on purpose: the hardware reads INC2 as a negative 32-bit value.
        let inc2 = inc1.wrapping_sub(rate_hz);
        if div_out_of_range(div) {
            return Err(Error::BadRate);
        }
        let coarse = div / 4;
        let div_reg =
            lfsr_code(coarse - COARSE_DIV_OFFSET) << DIV_COARSE_SHIFT | (div & DIV_FINE_MASK);

        let was_enabled = self.is_enabled(channel);
        self.disable(channel);
        let control = (self.regs.read32(ctrl) & !CTRL_CLEAR) | CTRL_SET;
        self.regs.write32(ctrl, control);
        self.regs.write32(self.reg(channel, REG_DIV)?, div_reg);
        self.regs.write32(self.reg(channel, REG_INC1)?, inc1);
        self.regs.write32(self.reg(channel, REG_INC2)?, inc2);
        // Presumably a neutral initial value for the accumulator.
        self.regs.write32(
            self.reg(channel, REG_ACCINIT)?,
            (inc1 ^ (1 << 31)).wrapping_sub(rate_hz),
        );
        if was_enabled {
            self.enable(channel);
        }
        Ok(Programmed { div, inc1, inc2 })
    }
}
