//! evdev input events → engine calls.

use vibe_rt::input::{self, InputEvent};
use vibe_wm::{Engine, WHEEL_NOTCH};

/// QEMU's virtio tablet reports the wheel as these buttons when it has no wheel axis.
const BTN_GEAR_DOWN: u16 = 0x150;
const BTN_GEAR_UP: u16 = 0x151;

/// Pixels per wheel notch: [`WHEEL_NOTCH`] at the UI scale, so a notch scrolls the same
/// distance on screen at every scale.
fn notch(eng: &Engine) -> i32 {
    eng.scale().px(WHEEL_NOTCH)
}

/// Pointer state accumulated between `SYN_REPORT`s.
#[derive(Default)]
pub struct Decoder {
    x: Option<i32>,
    y: Option<i32>,
    dx: i32,
    dy: i32,
    /// Kernel timestamp (ns) of the last key press handed to the engine (latency probe).
    pub last_key_ns: u64,
    /// Held Ctrl / Alt / Shift (bit 0/1/2), for the debug chord only.
    held: u8,
    /// Set when the debug chord (Ctrl+Alt+Shift+F12) was pressed.
    pub debug_chord: bool,
}

impl Decoder {
    pub fn feed(&mut self, eng: &mut Engine, now: u64, evs: &[InputEvent]) {
        for e in evs {
            match (e.ev_type, e.code) {
                (input::EV_ABS, input::ABS_X) => self.x = Some(e.value),
                (input::EV_ABS, input::ABS_Y) => self.y = Some(e.value),
                (input::EV_REL, input::REL_X) => self.dx = self.dx.saturating_add(e.value),
                (input::EV_REL, input::REL_Y) => self.dy = self.dy.saturating_add(e.value),
                (input::EV_REL, input::REL_WHEEL) => {
                    self.flush(eng, now);
                    eng.pointer_scroll(now, 0, e.value.saturating_mul(-notch(eng)));
                }
                (input::EV_REL, input::REL_HWHEEL) => {
                    self.flush(eng, now);
                    eng.pointer_scroll(now, e.value.saturating_mul(notch(eng)), 0);
                }
                (input::EV_SYN, input::SYN_REPORT) => self.flush(eng, now),
                (input::EV_SYN, input::SYN_DROPPED) => {
                    self.x = None;
                    self.y = None;
                    self.dx = 0;
                    self.dy = 0;
                }
                (input::EV_KEY, code) if e.value != input::KEY_REPEAT => {
                    // Pointer position first: a click lands where the pointer is now.
                    self.flush(eng, now);
                    let down = e.value == input::KEY_PRESSED;
                    match code {
                        BTN_GEAR_DOWN | BTN_GEAR_UP => {
                            if down {
                                let s = if code == BTN_GEAR_UP { -1 } else { 1 };
                                eng.pointer_scroll(now, 0, s * notch(eng));
                            }
                        }
                        c if c >= 0x100 => {
                            if let Some(b) = vibe_wm::button_from_evdev(c) {
                                eng.pointer_button(now, b, down);
                            }
                        }
                        c => {
                            let bit = match c {
                                input::KEY_LEFTCTRL | input::KEY_RIGHTCTRL => 1,
                                input::KEY_LEFTALT | input::KEY_RIGHTALT => 2,
                                input::KEY_LEFTSHIFT | input::KEY_RIGHTSHIFT => 4,
                                _ => 0,
                            };
                            if down {
                                self.held |= bit;
                                self.last_key_ns = e.time_ns;
                                if c == input::KEY_F12 && self.held == 7 {
                                    self.debug_chord = true;
                                }
                            } else {
                                self.held &= !bit;
                            }
                            eng.key(now, c, down);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn flush(&mut self, eng: &mut Engine, now: u64) {
        if self.x.is_some() || self.y.is_some() {
            let phys = eng.logical_to_phys(eng.pointer());
            let px = self.x.take().unwrap_or(phys.x);
            let py = self.y.take().unwrap_or(phys.y);
            let lp = eng.phys_to_logical(vibe_gfx::Point::new(px, py));
            eng.pointer_motion(now, lp.x, lp.y);
        }
        if self.dx != 0 || self.dy != 0 {
            eng.pointer_motion_relative(now, self.dx, self.dy);
            self.dx = 0;
            self.dy = 0;
        }
    }
}
