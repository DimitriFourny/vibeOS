//! Apple SN2400 ("Tigris") USB charger on I2C1 (`apple,sn2400`, iPhone 6 `n61`): read-only monitor.
//!
//! Phase 1 of the power plan: measure before changing anything. A kernel thread samples the
//! charger every [`PERIOD`] and logs one line. Nothing that controls charging is written: the
//! only write is the ADC "start conversion" command, which samples a channel and changes no
//! charging state.
//!
//! Register map and ADC scales from OrchardLinux `drivers/power/supply/apple_sn2400_charger.c`
//! (taken from iOS `AppleSN2400Charger`):
//! - `0x07` STATUS: bit 5 VBUS present, bit 7 charging
//! - `0x09` INPUT_LIMIT: input current = 90 mA + value * 10 mA (meaningless when CONTROL.OFF)
//! - `0x0d` CHARGE_LIMIT: battery charge-current cap, value * 10 mA (0 = not charging)
//! - `0x10` CONTROL: bit 3 OFF (input path disabled)
//! - `0x11` ADC_CONTROL: channel in bits 3:1, bit 4 START (self-clearing when done)
//! - `0x12` ADC_DATA: 8-bit result
//!
//! The battery gauge (bq27540 over HDQ on UART5, routed through this chip's HDQ mux) is not read
//! here; it needs an HDQ-over-UART master and comes in a later phase.

use core::time::Duration;

use super::i2c;
use crate::{dtb, info, sched, time, warn};

const REG_STATUS: u8 = 0x07;
const STATUS_VBUS: u8 = 1 << 5;
const STATUS_CHARGING: u8 = 1 << 7;
const REG_INPUT_LIMIT: u8 = 0x09;
const REG_CHARGE_LIMIT: u8 = 0x0d;
const REG_CONTROL: u8 = 0x10;
const CONTROL_OFF: u8 = 1 << 3;
const REG_ADC_CONTROL: u8 = 0x11;
const ADC_CHANNEL_MASK: u8 = 0b1110;
const ADC_START: u8 = 1 << 4;
const REG_ADC_DATA: u8 = 0x12;

const INPUT_MIN_MA: u32 = 90;
const INPUT_STEP_MA: u32 = 10;
const CHARGE_STEP_MA: u32 = 10;

/// Time between samples.
const PERIOD: Duration = Duration::from_secs(30);
/// ADC conversion timeout and poll step (the Linux driver uses 100 ms / 5 ms).
const ADC_TIMEOUT_NS: u64 = 100_000_000;
const ADC_POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
enum Channel {
    Vbus = 0,
    Ibus = 2,
    VddMain = 6,
    Tjunc = 8,
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("apple,sn2400").next() else {
        return;
    };
    // An I2C child's `reg` is its 7-bit address (#address-cells = 1, #size-cells = 0).
    let Some(addr) = node.prop_u32("reg").and_then(|a| u8::try_from(a).ok()) else {
        warn!("apple-sn2400: node has no I2C address");
        return;
    };
    let Some(status) = i2c::read_reg8_i2c1(addr, REG_STATUS) else {
        warn!("apple-sn2400: no answer at I2C1 {:#04x}", addr);
        return;
    };
    info!("apple-sn2400: charger at I2C1 {:#04x} (status {:#04x})", addr, status);
    let _ = sched::spawn("apple-sn2400", move || monitor(addr));
}

fn monitor(addr: u8) {
    loop {
        log_sample(addr);
        sched::sleep(PERIOD);
    }
}

/// Runs one conversion and returns the raw 8-bit result.
fn adc_raw(addr: u8, ch: Channel) -> Option<u8> {
    if !i2c::write_reg8_i2c1(addr, REG_ADC_CONTROL, (ch as u8 & ADC_CHANNEL_MASK) | ADC_START) {
        return None;
    }
    let deadline = time::now_ns() + ADC_TIMEOUT_NS;
    loop {
        sched::sleep(ADC_POLL);
        let ctl = i2c::read_reg8_i2c1(addr, REG_ADC_CONTROL)?;
        if ctl & ADC_START == 0 {
            return i2c::read_reg8_i2c1(addr, REG_ADC_DATA);
        }
        if time::now_ns() >= deadline {
            return None;
        }
    }
}

/// Converts a raw ADC result to mV, mA or milli-degrees C (scales from iOS, see the module doc).
fn adc_scale(ch: Channel, raw: u8) -> i32 {
    let v = raw as i32;
    match ch {
        Channel::Vbus => v * 25,
        Channel::Ibus => v * 78 / 10,
        Channel::VddMain => 2500 + v * 10,
        Channel::Tjunc => v * 1_827_553 / 1000 - 272_399,
    }
}

fn adc(addr: u8, ch: Channel) -> Option<i32> {
    adc_raw(addr, ch).map(|raw| adc_scale(ch, raw))
}

/// Input current limit in mA as the charger applies it (0 when the input path is off).
fn input_limit_ma(control: u8, input_reg: u8) -> u32 {
    if control & CONTROL_OFF != 0 {
        0
    } else {
        INPUT_MIN_MA + input_reg as u32 * INPUT_STEP_MA
    }
}

fn log_sample(addr: u8) {
    let regs = (
        i2c::read_reg8_i2c1(addr, REG_STATUS),
        i2c::read_reg8_i2c1(addr, REG_INPUT_LIMIT),
        i2c::read_reg8_i2c1(addr, REG_CONTROL),
        i2c::read_reg8_i2c1(addr, REG_CHARGE_LIMIT),
    );
    let (Some(status), Some(input), Some(control), Some(charge)) = regs else {
        warn!("apple-sn2400: register read failed");
        return;
    };
    let vbus = status & STATUS_VBUS != 0;
    let opt = |v: Option<i32>| v.unwrap_or(-1);
    let vbus_mv = opt(adc(addr, Channel::Vbus));
    // IBUS is only meaningful with a cable in.
    let ibus_ma = if vbus { opt(adc(addr, Channel::Ibus)) } else { 0 };
    let vsys_mv = opt(adc(addr, Channel::VddMain));
    let tj_c = adc(addr, Channel::Tjunc).map_or(-1, |m| m / 1000);
    info!(
        "power: t={}s vbus={} {}mV ibus={}mA vsys={}mV tj={}C ilim={}mA chglim={}mA charging={} ctl={:#04x}",
        time::now_ns() / 1_000_000_000,
        vbus as u8,
        vbus_mv,
        ibus_ma,
        vsys_mv,
        tj_c,
        input_limit_ma(control, input),
        charge as u32 * CHARGE_STEP_MA,
        (status & STATUS_CHARGING != 0) as u8,
        control
    );
}

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_adc_scales_match_ios() {
    assert_eq!(adc_scale(Channel::Vbus, 200), 5000);
    assert_eq!(adc_scale(Channel::Ibus, 64), 499);
    assert_eq!(adc_scale(Channel::VddMain, 135), 3850);
    // 168 * 1.827553 K - 272.399 = 34.63 C
    assert_eq!(adc_scale(Channel::Tjunc, 168) / 1000, 34);
});

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_input_limit_decodes() {
    assert_eq!(input_limit_ma(0, 41), 500);
    assert_eq!(input_limit_ma(CONTROL_OFF, 41), 0);
    assert_eq!(input_limit_ma(0, 0), INPUT_MIN_MA);
});

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_status_and_limits_decode() {
    assert_eq!(STATUS_VBUS, 0x20);
    assert_eq!(STATUS_CHARGING, 0x80);
    let status = STATUS_VBUS | STATUS_CHARGING;
    assert!(status & STATUS_VBUS != 0 && status & STATUS_CHARGING != 0);
    assert!(STATUS_VBUS & STATUS_CHARGING == 0);
    // Charge limit is value * 10 mA; input limit is 90 mA + value * 10 mA.
    assert_eq!(150u32 * CHARGE_STEP_MA, 1500);
    assert_eq!(input_limit_ma(0, 255), 90 + 2550);
    // Only the OFF bit gates the input path; other CONTROL bits do not.
    assert_eq!(input_limit_ma(!CONTROL_OFF, 41), 500);
    assert_eq!(CONTROL_OFF, 0x08);
    // ADC channel field fits bits 3:1 and never collides with START.
    for ch in [Channel::Vbus, Channel::Ibus, Channel::VddMain, Channel::Tjunc] {
        assert_eq!(ch as u8 & ADC_CHANNEL_MASK, ch as u8);
        assert_eq!(ch as u8 & ADC_START, 0);
    }
    assert_eq!(adc_scale(Channel::Vbus, 0), 0);
    assert_eq!(adc_scale(Channel::VddMain, 0), 2500);
});
