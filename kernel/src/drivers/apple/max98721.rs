//! MAX98721 speaker amplifiers of the iPad Air 2 (`j81`): two on I2C1, `0x31` (left, TDM slot 0)
//! and `0x34` (right, slot 1).
//!
//! The part has no public datasheet; its registers follow the MAX98925 map (the facts used here:
//! addresses, bit positions and the values iOS programs, as recorded in the Orchard notes
//! `docs/j81-audio.md`). This is an independent implementation of that sequence.
//!
//! Safety rules, all enforced here:
//! - nothing is touched unless the revision register (0xff) reads 0x80;
//! - `Amp::init` leaves both enables off and the gain at 0 (muted);
//! - the gain is capped at `GAIN_MAX` (8, the highest value ever heard on a J81, 2026-11-20);
//! - dropping an `Amp` switches it off (global enable first, then the blocks).

use core::time::Duration;

use super::i2c::{read_reg8_i2c1, write_reg8_i2c1};
use crate::{sched, warn};

const REV_VERSION: u8 = 0xff;
const REV_EXPECTED: u8 = 0x80;

const IRQ_CLEAR0: u8 = 0x0e;
const MAP0: u8 = 0x11;
const DAI_CLK_MODE1: u8 = 0x1a;
const DAI_CLK_MODE2: u8 = 0x1b;
const FORMAT: u8 = 0x20;
const TDM_SLOT_SELECT: u8 = 0x21;
const DOUT_CFG0: u8 = 0x22;
const DOUT_HIZ_CFG0: u8 = 0x27;
const DOUT_DRV_STRENGTH: u8 = 0x2b;
const FILTERS: u8 = 0x2c;
const GAIN: u8 = 0x2d;
const GAIN_RAMPING: u8 = 0x2e;
const SPK_AMP: u8 = 0x2f;
const THRESHOLD: u8 = 0x30;
const ALC_ATTACK: u8 = 0x31;
const ALC_ATTEN_RLS: u8 = 0x32;
const ALC_HOLD_RLS: u8 = 0x33;
const ALC_CONFIGURATION: u8 = 0x34;
const BOOST_CONVERTER: u8 = 0x35;
const BLOCK_ENABLE: u8 = 0x36;
const CONFIGURATION: u8 = 0x37;
const GLOBAL_ENABLE: u8 = 0x38;
const BOOST_LIMITER: u8 = 0x3a;

/// 16-bit slots (bits 7:6 = 1), TDM, one bit of delay, BCI, external BCLK Hi-Z: iOS's 0x57.
const FORMAT_TDM_16: u8 = 0x57;
/// DAI_CLK_MODE1: clocked from BCLK (bit 6), MDLL multiplier 6.
const CLK_MODE1_MASK: u8 = 0x4f;
const CLK_MODE1_VALUE: u8 = 0x46;
/// DAI_CLK_MODE2: sample-rate code 8 (48 kHz) in bits 7:4, consumer (bit 3 clear), 256 BCLK
/// per frame (BSEL 6).
const CLK_MODE2_48K_256: u8 = 8 << 4 | 6;
/// TDM_SLOT_SELECT: data input enable (bit 6), slot for the right and left inputs.
const TDM_DIN_EN: u8 = 1 << 6;
/// Flag-to-DOUT map iOS writes to 0x11..=0x19.
const MAP: [u8; 9] = [0xc0, 0x00, 0x00, 0xf0, 0x00, 0xab, 0x89, 0x00, 0x00];
/// BLOCK_ENABLE: boost (7), clock monitor (5), speaker (4); no IV-sense ADCs.
const BLOCKS_ON: u8 = 0xb0;
/// GLOBAL_ENABLE bit 7.
const GLOBAL_ON: u8 = 0x80;
const GAIN_MASK: u8 = 0x1f;
/// BOOST_LIMITER current-limit field, bits 7:3; 0x50 is the J81 speaker-config value.
const BST_ILIM_MASK: u8 = 0xf8;
const BST_ILIM_VALUE: u8 = 0x50;

/// Highest gain ever used on hardware with the driver-side attenuation (J81 test log, "gain 8").
pub const GAIN_MAX: u8 = 8;

/// Which amplifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// `0x31`, TDM slot 0 (bottom-left speaker in portrait).
    Left,
    /// `0x34`, TDM slot 1 (bottom-right speaker in portrait).
    Right,
}

impl Side {
    fn addr(self) -> u8 {
        match self {
            Side::Left => 0x31,
            Side::Right => 0x34,
        }
    }

    fn slot(self) -> u8 {
        match self {
            Side::Left => 0,
            Side::Right => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }
}

/// One initialised amplifier (both enables off until `enable`).
pub struct Amp {
    side: Side,
    gain: u8,
    on: bool,
}

fn wr(side: Side, reg: u8, val: u8) -> bool {
    let ok = write_reg8_i2c1(side.addr(), reg, val);
    if !ok {
        warn!("max98721: {} write {:#04x} failed", side.name(), reg);
    }
    ok
}

fn update(side: Side, reg: u8, mask: u8, val: u8) -> bool {
    match read_reg8_i2c1(side.addr(), reg) {
        Some(old) => wr(side, reg, (old & !mask) | (val & mask)),
        None => {
            warn!("max98721: {} read {:#04x} failed", side.name(), reg);
            false
        }
    }
}

impl Amp {
    /// Checks the revision and programs the TDM/protection setup with the outputs off.
    /// `gain` is capped at `GAIN_MAX`. `None` (logged) if the part does not answer as a
    /// MAX98721 or any write fails; the amplifier is left off.
    pub fn init(side: Side, gain: u8) -> Option<Amp> {
        match read_reg8_i2c1(side.addr(), REV_VERSION) {
            Some(REV_EXPECTED) => {}
            Some(other) => {
                warn!(
                    "max98721: {} revision {:#04x}, expected {:#04x}: refusing",
                    side.name(),
                    other,
                    REV_EXPECTED
                );
                return None;
            }
            None => {
                warn!("max98721: {} does not answer on I2C1", side.name());
                return None;
            }
        }
        let mut amp = Amp {
            side,
            gain: gain.min(GAIN_MAX),
            on: false,
        };
        // Any failure drops `amp`, which switches the part off.
        amp.program().then_some(amp)
    }

    fn program(&mut self) -> bool {
        let s = self.side;
        // Both enables off first, so nothing is live while the rest is written.
        let mut ok = wr(s, GLOBAL_ENABLE, 0) && wr(s, BLOCK_ENABLE, 0);
        for (i, v) in MAP.iter().enumerate() {
            ok = ok && wr(s, MAP0 + i as u8, *v);
        }
        ok = ok
            && wr(s, FORMAT, FORMAT_TDM_16)
            && update(s, DAI_CLK_MODE1, CLK_MODE1_MASK, CLK_MODE1_VALUE)
            && wr(s, DAI_CLK_MODE2, CLK_MODE2_48K_256)
            && wr(
                s,
                TDM_SLOT_SELECT,
                TDM_DIN_EN | s.slot() << 3 | s.slot(),
            );
        // IV-sense data outputs off and Hi-Z in every slot, weakest drive.
        for i in 0..5 {
            ok = ok && wr(s, DOUT_CFG0 + i, 0);
        }
        for i in 0..4 {
            ok = ok && wr(s, DOUT_HIZ_CFG0 + i, 0xff);
        }
        ok = ok && wr(s, DOUT_DRV_STRENGTH, 0x02);
        // Speaker-config record of the J81 ADT (both amplifiers use the same one).
        for (reg, v) in [
            (FILTERS, 0xd1),
            (GAIN_RAMPING, 0x00),
            (SPK_AMP, 0x00),
            (THRESHOLD, 0x2a),
            (ALC_ATTACK, 0x00),
            (ALC_ATTEN_RLS, 0x84),
            (ALC_HOLD_RLS, 0x00),
            (ALC_CONFIGURATION, 0x03),
            (BOOST_CONVERTER, 0x01),
            (CONFIGURATION, 0x03),
        ] {
            ok = ok && wr(s, reg, v);
        }
        // Clear stale interrupt flags, stay muted, set the boost current limit.
        for i in 0..3 {
            ok = ok && wr(s, IRQ_CLEAR0 + i, 0xff);
        }
        ok && update(s, GAIN, GAIN_MASK, 0) && update(s, BOOST_LIMITER, BST_ILIM_MASK, BST_ILIM_VALUE)
    }

    pub fn side(&self) -> Side {
        self.side
    }

    pub fn gain(&self) -> u8 {
        self.gain
    }

    /// Sets the (capped) gain, turns the blocks on and then the global enable, and waits the
    /// 1.5 ms iOS waits. Call right before the stream starts. On a failed write the amplifier
    /// is switched off again.
    pub fn enable(&mut self) -> bool {
        let s = self.side;
        let ok = update(s, GAIN, GAIN_MASK, self.gain) && wr(s, BLOCK_ENABLE, BLOCKS_ON) && {
            self.on = true;
            wr(s, GLOBAL_ENABLE, GLOBAL_ON)
        };
        if !ok {
            self.disable();
            return false;
        }
        sched::sleep(Duration::from_micros(2000));
        true
    }

    /// Global enable off first, then 9 ms (iOS), then the blocks, then the gain back to 0.
    /// Safe to call when already off.
    pub fn disable(&mut self) {
        let s = self.side;
        let _ = write_reg8_i2c1(s.addr(), GLOBAL_ENABLE, 0);
        if self.on {
            sched::sleep(Duration::from_millis(10));
        }
        let _ = write_reg8_i2c1(s.addr(), BLOCK_ENABLE, 0);
        let _ = update(s, GAIN, GAIN_MASK, 0);
        self.on = false;
    }
}

impl Drop for Amp {
    fn drop(&mut self) {
        self.disable();
    }
}
