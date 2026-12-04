//! Physical buttons driver (`gpio-keys`) on Apple A8 / iPhone 6 (`n61`).
//!
//! Reads `/gpio-keys` children from the DTB (`Home`, `Power`, `Vol+`, `Vol-`, `Mute`),
//! polls them every 20 ms in a lightweight kernel thread, and publishes Linux evdev `EV_KEY`
//! events into `drivers::input`.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use super::pinctrl;
use crate::drivers::input::{self, DeviceKind, InputDeviceInfo, InputEvent, ev};
use crate::sync::{Once, SpinLock};
use crate::{dtb, info, sched, time};

struct GpioKey {
    pin: u32,
    active_low: bool,
    code: u16,
    pressed: bool,
}

static KEYS: Once<(u8, SpinLock<Vec<GpioKey>>)> = Once::new();

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn init() {
    if !pinctrl::available() {
        return;
    }
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("gpio-keys").next() else {
        return;
    };

    let mut keys = Vec::new();
    for child in node.children() {
        let Some(gpios) = child.prop("gpios") else {
            continue;
        };
        if gpios.len() < 12 {
            continue;
        }
        let Some(pin) = be32(gpios, 4) else { continue };
        let Some(flags) = be32(gpios, 8) else { continue };
        let Some(code) = child.prop_u32("linux,code") else {
            continue;
        };
        let active_low = (flags & 1) != 0;
        pinctrl::set_input(pin);
        let raw_high = pinctrl::get_pin(pin);
        let pressed = if active_low { !raw_high } else { raw_high };
        keys.push(GpioKey {
            pin,
            active_low,
            code: code as u16,
            pressed,
        });
    }
    if keys.is_empty() {
        return;
    }

    let dev_id = input::register_device(InputDeviceInfo {
        id: 0,
        kind: DeviceKind::Keyboard,
        name: String::from("Apple GPIO Keys"),
        abs: [None, None],
        keys: keys.len() as u32,
        ids: (0x19, 0x05ac, 0x7000, 1), // BUS_HOST, Apple, T7000
    });
    info!(
        "apple-keys: registered {} physical buttons (dev {})",
        keys.len(),
        dev_id
    );

    let _ = KEYS.set((dev_id, SpinLock::new(keys)));
    let _ = sched::spawn("apple-keys", poll_thread);
}

fn poll_thread() {
    let Some((dev_id, keys_lock)) = KEYS.get() else {
        return;
    };
    let id = *dev_id;

    loop {
        sched::sleep(Duration::from_millis(20));
        let now = time::now_ns();
        let mut keys = keys_lock.lock();
        for k in keys.iter_mut() {
            let high = pinctrl::get_pin(k.pin);
            let pressed = if k.active_low { !high } else { high };
            if pressed != k.pressed {
                k.pressed = pressed;
                if pressed {
                    match k.code {
                        0x73 => super::backlight::step_brightness(260),  // KEY_VOLUMEUP
                        0x72 => super::backlight::step_brightness(-260), // KEY_VOLUMEDOWN
                        0x74 => super::backlight::toggle_sleep(),        // KEY_POWER
                        _ => {}
                    }
                }
                let val = if pressed { 1 } else { 0 };
                let batch = [
                    InputEvent {
                        time_ns: now,
                        device: id,
                        kind: DeviceKind::Keyboard as u8,
                        ev_type: ev::EV_KEY,
                        code: k.code,
                        _reserved: 0,
                        value: val,
                        raw: val,
                    },
                    InputEvent {
                        time_ns: now,
                        device: id,
                        kind: DeviceKind::Keyboard as u8,
                        ev_type: ev::EV_SYN,
                        code: ev::SYN_REPORT,
                        _reserved: 0,
                        value: 0,
                        raw: 0,
                    },
                ];
                input::publish(&batch);
            }
        }
    }
}
