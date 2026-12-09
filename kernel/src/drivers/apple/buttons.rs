//! Physical buttons driver (`gpio-keys`) on Apple A8 / iPhone 6 (`n61`).
//!
//! Reads `/gpio-keys` children from the DTB (`Home`, `Power`, `Vol+`, `Vol-`, `Mute`),
//! and publishes Linux evdev `EV_KEY` events into `drivers::input`. Each edge on a pin wakes the
//! `apple-keys` thread; when the pinctrl has no interrupts (or `gpioirq=0`, or a key sits on
//! another GPIO controller) the thread polls every 20 ms instead.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use super::pinctrl::{self, IrqMode};
use crate::drivers::input::{self, DeviceKind, InputDeviceInfo, InputEvent, ev};
use crate::sync::{Event, Once, SpinLock};
use crate::{dtb, info, sched, time};

struct GpioKey {
    pin: u32,
    active_low: bool,
    code: u16,
    pressed: bool,
    /// The key's GPIO is on the SoC pinctrl (the PMIC's GPIOs are not interrupt driven here).
    soc: bool,
}

/// Mechanical bounce settles well within this.
const DEBOUNCE: Duration = Duration::from_millis(5);
const POLL: Duration = Duration::from_millis(20);

static KEYS: Once<(u8, SpinLock<Vec<GpioKey>>, bool)> = Once::new();
static KEY_EVENT: Event = Event::new();

// Root compatibles: Linux arch/arm64/boot/dts/apple/t700{0,1}-*.dts.
const SOC_IDS: &[(&str, u16)] = &[("apple,t7000", 0x7000), ("apple,t7001", 0x7001)];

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
        let Some(phandle) = be32(gpios, 0) else {
            continue;
        };
        let Some(pin) = be32(gpios, 4) else { continue };
        let Some(flags) = be32(gpios, 8) else {
            continue;
        };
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
            soc: pinctrl::is_this_controller(phandle),
        });
    }
    if keys.is_empty() {
        return;
    }
    // Interrupts only if every key can have one: a single polled key needs the poll loop anyway.
    let irq = pinctrl::irq_enabled()
        && keys.iter().all(|k| k.soc)
        && keys
            .iter()
            .all(|k| pinctrl::request_irq(k.pin, IrqMode::Both, &KEY_EVENT));
    if irq {
        // One scan at start-up catches a change between reading the keys and arming the pins.
        KEY_EVENT.set();
    }

    let product = SOC_IDS
        .iter()
        .find_map(|(compat, id)| {
            fdt.root()
                .filter(|root| root.is_compatible(compat))
                .map(|_| *id)
        })
        .unwrap_or(0);
    let dev_id = input::register_device(InputDeviceInfo {
        id: 0,
        kind: DeviceKind::Keyboard,
        name: String::from("Apple GPIO Keys"),
        abs: [None, None],
        keys: keys.len() as u32,
        ids: (0x19, 0x05ac, product, 1), // BUS_HOST, Apple, SoC
    });
    info!(
        "apple-keys: registered {} physical buttons (dev {}, {})",
        keys.len(),
        dev_id,
        if irq { "interrupt driven" } else { "polling" }
    );

    let _ = KEYS.set((dev_id, SpinLock::new(keys), irq));
    let _ = sched::spawn("apple-keys", poll_thread);
}

fn poll_thread() {
    let Some((dev_id, keys_lock, irq)) = KEYS.get() else {
        return;
    };
    let id = *dev_id;

    loop {
        if *irq {
            KEY_EVENT.wait();
            sched::sleep(DEBOUNCE);
            // Reset after the debounce and before the scan: an edge from here on re-arms the
            // event, and the scan below reads the settled level either way.
            KEY_EVENT.reset();
        } else {
            sched::sleep(POLL);
        }
        let now = time::now_ns();
        let mut keys = keys_lock.lock();
        for k in keys.iter_mut() {
            let high = pinctrl::get_pin(k.pin);
            let pressed = if k.active_low { !high } else { high };
            if pressed != k.pressed {
                k.pressed = pressed;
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
                if super::backlight::filter_input(&batch[0]) {
                    if pressed {
                        match k.code {
                            0x73 => super::backlight::step_brightness(260), // KEY_VOLUMEUP
                            0x72 => super::backlight::step_brightness(-260), // KEY_VOLUMEDOWN
                            0x74 => {
                                super::backlight::toggle_sleep();
                                super::backlight::suppress_until_release(id, k.code);
                            } // KEY_POWER
                            0xac => super::drv2604::on_home_press(), // KEY_HOMEPAGE
                            _ => {}
                        }
                    }
                    input::publish_unfiltered(&batch);
                } else {
                    // Complete the filtered packet without publishing its SYN_REPORT.
                    super::backlight::filter_input(&batch[1]);
                }
            }
        }
    }
}
