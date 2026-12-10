//! Output and input access for the GPIO lines exposed by the D2186 PMIC.
//!
//! Register facts come from OrchardLinux `drivers/gpio/gpio-apple-d2365.c` (GPL-2.0-only),
//! which also handles `apple,d2186-pmic-gpio`. Only register facts are used here; no code is copied.

use super::i2c;
use crate::{dtb, info};

const GPIO_CONFIG_BASE: u16 = 0x400;
const GPIO_INPUT_BASE: u16 = 0x63;
const MAX_LINE: u32 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpioError {
    InvalidLine,
    ReservedLine,
    MissingController,
    MissingPmic,
    MissingReservedRanges,
    ReadFailed,
    WriteFailed,
    ReadbackMismatch,
}

trait RegisterIo {
    fn read(&mut self, reg: u16) -> Option<u8>;
    fn write(&mut self, reg: u16, value: u8) -> bool;
}

struct PmicIo(u8);

impl RegisterIo for PmicIo {
    fn read(&mut self, reg: u16) -> Option<u8> {
        i2c::read_reg16(self.0, reg)
    }

    fn write(&mut self, reg: u16, value: u8) -> bool {
        i2c::write_reg16(self.0, reg, value)
    }
}

/// Drives a non-reserved D2186 GPIO as an output and verifies the configuration byte.
pub fn set_output(line: u32, high: bool) -> Result<(), GpioError> {
    let (addr, reserved) = gpio_context(line)?;
    set_output_with(&mut PmicIo(addr), line, high, reserved)
}

/// Reads the sampled input level of a non-reserved D2186 GPIO.
pub fn get(line: u32) -> Result<bool, GpioError> {
    let (addr, _) = gpio_context(line)?;
    let reg = GPIO_INPUT_BASE + (line / 8) as u16;
    let value = i2c::read_reg16(addr, reg).ok_or(GpioError::ReadFailed)?;
    Ok(value & (1 << (line % 8)) != 0)
}

/// Finds the WLAN regulator's GPIO line through its DT phandles.
pub fn wlan_vdd_line() -> Result<u32, GpioError> {
    let fdt = dtb::get();
    let wifi = fdt
        .find_compatible("pci14e4,43ab")
        .next()
        .ok_or(GpioError::MissingController)?;
    let regulator = fdt
        .find_phandle(
            wifi.prop_u32("vdd-supply")
                .ok_or(GpioError::MissingController)?,
        )
        .ok_or(GpioError::MissingController)?;
    let prop = regulator.prop("gpio").ok_or(GpioError::MissingController)?;
    let phandle = be32(prop, 0).ok_or(GpioError::MissingController)?;
    let line = be32(prop, 4).ok_or(GpioError::MissingController)?;
    let controller = fdt
        .find_phandle(phandle)
        .filter(|node| node.is_compatible("apple,d2186-pmic-gpio"))
        .ok_or(GpioError::MissingController)?;
    validate_line(line, controller.prop("gpio-reserved-ranges"))?;
    Ok(line)
}

/// Requests WLAN regulator state through its DT-described GPIO.
pub fn set_wlan_vdd(enabled: bool) -> Result<(), GpioError> {
    set_output(wlan_vdd_line()?, enabled)
}

fn gpio_context(line: u32) -> Result<(u8, &'static [u8]), GpioError> {
    let fdt = dtb::get();
    let controller = fdt
        .find_compatible("apple,d2186-pmic-gpio")
        .next()
        .ok_or(GpioError::MissingController)?;
    let reserved = controller
        .prop("gpio-reserved-ranges")
        .ok_or(GpioError::MissingReservedRanges)?;
    validate_line(line, Some(reserved))?;
    let pmic = fdt
        .find_compatible("apple,i2c-pmic")
        .find(|node| {
            node.children()
                .any(|child| child.is_compatible("apple,d2186-pmic-gpio"))
        })
        .ok_or(GpioError::MissingPmic)?;
    let addr = u8::try_from(pmic.prop_u32("reg").ok_or(GpioError::MissingPmic)?)
        .map_err(|_| GpioError::MissingPmic)?;
    Ok((addr, reserved))
}

fn validate_line(line: u32, ranges: Option<&[u8]>) -> Result<(), GpioError> {
    if line > MAX_LINE {
        return Err(GpioError::InvalidLine);
    }
    let ranges = ranges.ok_or(GpioError::MissingReservedRanges)?;
    if ranges.len() % 8 != 0 {
        return Err(GpioError::MissingReservedRanges);
    }
    for pair in ranges.as_chunks::<8>().0 {
        let start = be32(pair, 0).ok_or(GpioError::MissingReservedRanges)?;
        let count = be32(pair, 4).ok_or(GpioError::MissingReservedRanges)?;
        if line >= start && line < start.saturating_add(count) {
            return Err(GpioError::ReservedLine);
        }
    }
    Ok(())
}

fn set_output_with(
    io: &mut impl RegisterIo,
    line: u32,
    high: bool,
    reserved: &[u8],
) -> Result<(), GpioError> {
    validate_line(line, Some(reserved))?;
    let reg = GPIO_CONFIG_BASE + (2 * line) as u16;
    let old = io.read(reg).ok_or(GpioError::ReadFailed)?;
    let new = output_config(old, high);
    info!(
        "d2186-gpio: write line={} reg={:#x} old={:#04x} new={:#04x}",
        line, reg, old, new
    );
    if !io.write(reg, new) {
        return Err(GpioError::WriteFailed);
    }
    if io.read(reg) != Some(new) {
        return Err(GpioError::ReadbackMismatch);
    }
    info!(
        "d2186-gpio: line={} output={} readback verified {:#04x}",
        line, high, new
    );
    Ok(())
}

fn output_config(old: u8, high: bool) -> u8 {
    (old & 0x05) | if high { 0x02 } else { 0 }
}

fn be32(bytes: &[u8], offset: usize) -> Option<u32> {
    let value = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes(value.try_into().ok()?))
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn d2186_gpio_output_byte_fake_register() {
        struct FakeRegister {
            address: u16,
            value: u8,
            writes: u8,
        }
        impl RegisterIo for FakeRegister {
            fn read(&mut self, reg: u16) -> Option<u8> {
                (reg == self.address).then_some(self.value)
            }
            fn write(&mut self, reg: u16, value: u8) -> bool {
                if reg != self.address {
                    return false;
                }
                self.value = value;
                self.writes += 1;
                true
            }
        }
        let ranges = [
            0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 11, 0, 0, 0, 10,
        ];
        let mut fake = FakeRegister {
            address: 0x414,
            value: 0xf7,
            writes: 0,
        };
        assert_eq!(set_output_with(&mut fake, 10, true, &ranges), Ok(()));
        assert_eq!(fake.value, 0x07);
        assert_eq!(fake.writes, 1);
        assert_eq!(
            set_output_with(&mut fake, 9, true, &ranges),
            Err(GpioError::ReservedLine)
        );
        assert_eq!(fake.writes, 1);
        assert_eq!(
            set_output_with(&mut fake, 21, true, &ranges),
            Err(GpioError::InvalidLine)
        );
        assert_eq!(fake.writes, 1);
    }
);
