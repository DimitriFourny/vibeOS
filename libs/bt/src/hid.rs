//! Classic Bluetooth HID Boot Protocol (keyboard and mouse) mapped to vibeOS evdev codes.
//!
//! References:
//! - Bluetooth Human Interface Device (HID) Profile v1.1.1, Sec 7.4 (HIDP Transactions) and
//!   Sec 7.5.1 (Boot Protocol Mode, Table 7.12: Report ID `0x01` = Keyboard, `0x02` = Mouse)
//! - USB Device Class Definition for HID v1.11, Appendix B.1 (Boot Keyboard 8-byte report)
//!   and Appendix B.2 (Boot Mouse 3-byte report + optional wheel byte)
//! - USB HID Usage Tables v1.12, Section 10 (Keyboard/Keypad Page `0x07`)
//!
//! Emitted scan codes and relative-axis codes match Linux evdev numbering used by
//! `kernel/src/drivers/input.rs`, `libs/abi` (`vibe_abi::input`), and `libs/wm/src/keymap.rs`.

use alloc::vec::Vec;

use crate::Error;

/// Linux evdev event types and codes matching `vibe_abi::input` and `vibe_wm::keymap::evdev`.
pub mod evdev {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const SYN_REPORT: u16 = 0x00;

    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;
    pub const REL_WHEEL: u16 = 0x08;

    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    pub const BTN_SIDE: u16 = 0x113;
    pub const BTN_EXTRA: u16 = 0x114;

    pub const KEY_ESC: u16 = 1;
    pub const KEY_1: u16 = 2;
    pub const KEY_0: u16 = 11;
    pub const KEY_MINUS: u16 = 12;
    pub const KEY_EQUAL: u16 = 13;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_A: u16 = 30;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_KPASTERISK: u16 = 55;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_F1: u16 = 59;
    pub const KEY_NUMLOCK: u16 = 69;
    pub const KEY_SCROLLLOCK: u16 = 70;
    pub const KEY_KP7: u16 = 71;
    pub const KEY_KPMINUS: u16 = 74;
    pub const KEY_KPPLUS: u16 = 78;
    pub const KEY_KP0: u16 = 82;
    pub const KEY_KPDOT: u16 = 83;
    pub const KEY_102ND: u16 = 86;
    pub const KEY_F11: u16 = 87;
    pub const KEY_F12: u16 = 88;
    pub const KEY_KPENTER: u16 = 96;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_KPSLASH: u16 = 98;
    pub const KEY_SYSRQ: u16 = 99;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_PAGEUP: u16 = 104;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_PAGEDOWN: u16 = 109;
    pub const KEY_INSERT: u16 = 110;
    pub const KEY_DELETE: u16 = 111;
    pub const KEY_MUTE: u16 = 113;
    pub const KEY_VOLUMEDOWN: u16 = 114;
    pub const KEY_VOLUMEUP: u16 = 115;
    pub const KEY_PAUSE: u16 = 119;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_RIGHTMETA: u16 = 126;
    pub const KEY_COMPOSE: u16 = 127;
}

/// Bluetooth HIDP Transaction Type nibbles (BT HID Profile v1.1.1, Sec 7.4, Table 7.1).
pub mod trans {
    pub const HANDSHAKE: u8 = 0x00;
    pub const HID_CONTROL: u8 = 0x10;
    pub const GET_REPORT: u8 = 0x40;
    pub const SET_REPORT: u8 = 0x50;
    pub const GET_PROTOCOL: u8 = 0x60;
    pub const SET_PROTOCOL: u8 = 0x70;
    pub const DATA: u8 = 0xA0;

    /// `DATA | INPUT` transaction header (`0xA1`, BT HID Profile v1.1.1, Sec 7.4.9).
    pub const DATA_INPUT: u8 = DATA | 0x01;
}

/// Boot protocol Report IDs on the Classic HID Interrupt channel (BT HID Profile v1.1.1, Table 7.12).
pub mod boot_report_id {
    pub const KEYBOARD: u8 = 0x01;
    pub const MOUSE: u8 = 0x02;
}

/// Protocol selection for `SET_PROTOCOL` on the HID Control channel (BT HID Profile v1.1.1, Sec 7.4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HidProtocol {
    /// Boot Protocol Mode (`0x00`, header byte `0x70`).
    Boot = 0x00,
    /// Report Protocol Mode (`0x01`, header byte `0x71`).
    Report = 0x01,
}

/// Handshake status returned by the device on the HID Control channel (BT HID Profile v1.1.1, Sec 7.4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HandshakeResult {
    Successful = 0x00,
    NotReady = 0x01,
    ErrInvalidReportId = 0x02,
    ErrUnsupportedRequest = 0x03,
    ErrInvalidParameter = 0x04,
    ErrUnknown = 0x0E,
    ErrFatal = 0x0F,
}

impl HandshakeResult {
    /// Converts the low 4-bit handshake parameter nibble into [`HandshakeResult`].
    pub const fn from_nibble(n: u8) -> Option<Self> {
        match n {
            0x00 => Some(Self::Successful),
            0x01 => Some(Self::NotReady),
            0x02 => Some(Self::ErrInvalidReportId),
            0x03 => Some(Self::ErrUnsupportedRequest),
            0x04 => Some(Self::ErrInvalidParameter),
            0x0E => Some(Self::ErrUnknown),
            0x0F => Some(Self::ErrFatal),
            _ => None,
        }
    }
}

/// Encodes a `SET_PROTOCOL` request for the HID Control channel (`PSM_HID_CONTROL = 17`).
///
/// Reference: Bluetooth HID Profile v1.1.1, Sec 7.4.7 (`0x70` = Boot, `0x71` = Report).
pub const fn encode_set_protocol(protocol: HidProtocol) -> [u8; 1] {
    [trans::SET_PROTOCOL | (protocol as u8)]
}

/// Encodes a `GET_PROTOCOL` request (`0x60`) for the HID Control channel (Sec 7.4.6).
pub const fn encode_get_protocol() -> [u8; 1] {
    [trans::GET_PROTOCOL]
}

/// Decodes a `HANDSHAKE` response received on the HID Control channel (Sec 7.4.1).
pub fn decode_handshake(pkt: &[u8]) -> Result<HandshakeResult, Error> {
    if pkt.is_empty() {
        return Err(Error::BufferTooShort);
    }
    if (pkt[0] & 0xF0) != trans::HANDSHAKE {
        return Err(Error::InvalidFormat);
    }
    HandshakeResult::from_nibble(pkt[0] & 0x0F).ok_or(Error::InvalidFormat)
}

/// Raw evdev-compatible event triplet matching `vibe_abi::InputEvent` fields (`ev_type`, `code`, `value`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvdevEvent {
    pub ev_type: u16,
    pub code: u16,
    pub value: i32,
}

/// High-level translated HID input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidEvent {
    /// Keyboard key or modifier transition (`code` is Linux evdev `KEY_*`).
    Key { code: u16, pressed: bool },
    /// Mouse button transition (`code` is Linux evdev `BTN_*`).
    Button { code: u16, pressed: bool },
    /// Relative pointer displacement (`REL_X`, `REL_Y`).
    RelMove { dx: i8, dy: i8 },
    /// Vertical scroll wheel delta (`REL_WHEEL`).
    Wheel(i8),
}

impl HidEvent {
    /// Appends the equivalent Linux evdev `(ev_type, code, value)` event(s) into `out`.
    pub fn push_evdev(self, out: &mut Vec<EvdevEvent>) {
        match self {
            Self::Key { code, pressed } | Self::Button { code, pressed } => {
                out.push(EvdevEvent {
                    ev_type: evdev::EV_KEY,
                    code,
                    value: i32::from(pressed),
                });
            }
            Self::RelMove { dx, dy } => {
                if dx != 0 {
                    out.push(EvdevEvent {
                        ev_type: evdev::EV_REL,
                        code: evdev::REL_X,
                        value: dx as i32,
                    });
                }
                if dy != 0 {
                    out.push(EvdevEvent {
                        ev_type: evdev::EV_REL,
                        code: evdev::REL_Y,
                        value: dy as i32,
                    });
                }
            }
            Self::Wheel(delta) => {
                if delta != 0 {
                    out.push(EvdevEvent {
                        ev_type: evdev::EV_REL,
                        code: evdev::REL_WHEEL,
                        value: delta as i32,
                    });
                }
            }
        }
    }
}

/// Converts a sequence of [`HidEvent`]s from one report into evdev events terminated by `EV_SYN/SYN_REPORT`.
pub fn to_evdev_batch(events: &[HidEvent]) -> Vec<EvdevEvent> {
    let mut out = Vec::with_capacity(events.len() + 2);
    for &ev in events {
        ev.push_evdev(&mut out);
    }
    if !out.is_empty() {
        out.push(EvdevEvent {
            ev_type: evdev::EV_SYN,
            code: evdev::SYN_REPORT,
            value: 0,
        });
    }
    out
}

/// Maps a USB HID Usage Page `0x07` (Keyboard/Keypad) usage ID to a Linux evdev `KEY_*` code
/// matching `vibe-wm::keymap::evdev`.
///
/// Reference: USB HID Usage Tables v1.12, Section 10.
pub const fn hid_usage_to_evdev(usage: u8) -> Option<u16> {
    match usage {
        // Letters A..Z (USB HID 0x04..=0x1D) -> QWERTY evdev scan codes
        0x04 => Some(30), // A
        0x05 => Some(48), // B
        0x06 => Some(46), // C
        0x07 => Some(32), // D
        0x08 => Some(18), // E
        0x09 => Some(33), // F
        0x0A => Some(34), // G
        0x0B => Some(35), // H
        0x0C => Some(23), // I
        0x0D => Some(36), // J
        0x0E => Some(37), // K
        0x0F => Some(38), // L
        0x10 => Some(50), // M
        0x11 => Some(49), // N
        0x12 => Some(24), // O
        0x13 => Some(25), // P
        0x14 => Some(16), // Q
        0x15 => Some(19), // R
        0x16 => Some(31), // S
        0x17 => Some(20), // T
        0x18 => Some(22), // U
        0x19 => Some(47), // V
        0x1A => Some(17), // W
        0x1B => Some(45), // X
        0x1C => Some(21), // Y
        0x1D => Some(44), // Z

        // Top-row digits 1..9, 0 (0x1E..=0x27)
        0x1E..=0x26 => Some(evdev::KEY_1 + (usage - 0x1E) as u16),
        0x27 => Some(evdev::KEY_0),

        // Control and punctuation keys (0x28..=0x39)
        0x28 => Some(evdev::KEY_ENTER),
        0x29 => Some(evdev::KEY_ESC),
        0x2A => Some(evdev::KEY_BACKSPACE),
        0x2B => Some(evdev::KEY_TAB),
        0x2C => Some(evdev::KEY_SPACE),
        0x2D => Some(evdev::KEY_MINUS),
        0x2E => Some(evdev::KEY_EQUAL),
        0x2F => Some(26), // KEY_LEFTBRACE '['
        0x30 => Some(27), // KEY_RIGHTBRACE ']'
        0x31 | 0x32 => Some(43), // KEY_BACKSLASH / Non-US '#'
        0x33 => Some(39), // KEY_SEMICOLON
        0x34 => Some(40), // KEY_APOSTROPHE
        0x35 => Some(41), // KEY_GRAVE
        0x36 => Some(51), // KEY_COMMA
        0x37 => Some(52), // KEY_DOT
        0x38 => Some(53), // KEY_SLASH
        0x39 => Some(evdev::KEY_CAPSLOCK),

        // Function keys F1..F12 (0x3A..=0x45)
        0x3A..=0x43 => Some(evdev::KEY_F1 + (usage - 0x3A) as u16),
        0x44 => Some(evdev::KEY_F11),
        0x45 => Some(evdev::KEY_F12),

        // Navigation & editing cluster (0x46..=0x52)
        0x46 => Some(evdev::KEY_SYSRQ),
        0x47 => Some(evdev::KEY_SCROLLLOCK),
        0x48 => Some(evdev::KEY_PAUSE),
        0x49 => Some(evdev::KEY_INSERT),
        0x4A => Some(evdev::KEY_HOME),
        0x4B => Some(evdev::KEY_PAGEUP),
        0x4C => Some(evdev::KEY_DELETE),
        0x4D => Some(evdev::KEY_END),
        0x4E => Some(evdev::KEY_PAGEDOWN),
        0x4F => Some(evdev::KEY_RIGHT),
        0x50 => Some(evdev::KEY_LEFT),
        0x51 => Some(evdev::KEY_DOWN),
        0x52 => Some(evdev::KEY_UP),

        // Keypad (0x53..=0x63)
        0x53 => Some(evdev::KEY_NUMLOCK),
        0x54 => Some(evdev::KEY_KPSLASH),
        0x55 => Some(evdev::KEY_KPASTERISK),
        0x56 => Some(evdev::KEY_KPMINUS),
        0x57 => Some(evdev::KEY_KPPLUS),
        0x58 => Some(evdev::KEY_KPENTER),
        0x59 => Some(79), // KP1
        0x5A => Some(80), // KP2
        0x5B => Some(81), // KP3
        0x5C => Some(75), // KP4
        0x5D => Some(76), // KP5
        0x5E => Some(77), // KP6
        0x5F => Some(evdev::KEY_KP7),
        0x60 => Some(72), // KP8
        0x61 => Some(73), // KP9
        0x62 => Some(evdev::KEY_KP0),
        0x63 => Some(evdev::KEY_KPDOT),

        // Non-US backslash, Application/Compose, Media keys
        0x64 => Some(evdev::KEY_102ND),
        0x65 => Some(evdev::KEY_COMPOSE),
        0x7F => Some(evdev::KEY_MUTE),
        0x80 => Some(evdev::KEY_VOLUMEUP),
        0x81 => Some(evdev::KEY_VOLUMEDOWN),

        // Explicit modifier usages (0xE0..=0xE7)
        0xE0 => Some(evdev::KEY_LEFTCTRL),
        0xE1 => Some(evdev::KEY_LEFTSHIFT),
        0xE2 => Some(evdev::KEY_LEFTALT),
        0xE3 => Some(evdev::KEY_LEFTMETA),
        0xE4 => Some(evdev::KEY_RIGHTCTRL),
        0xE5 => Some(evdev::KEY_RIGHTSHIFT),
        0xE6 => Some(evdev::KEY_RIGHTALT),
        0xE7 => Some(evdev::KEY_RIGHTMETA),

        _ => None,
    }
}

/// Modifier bitmask to evdev code table (USB HID 1.11 Appendix B.1, byte 0).
const MODIFIER_EVDEV: [u16; 8] = [
    evdev::KEY_LEFTCTRL,   // bit 0
    evdev::KEY_LEFTSHIFT,  // bit 1
    evdev::KEY_LEFTALT,    // bit 2
    evdev::KEY_LEFTMETA,   // bit 3
    evdev::KEY_RIGHTCTRL,  // bit 4
    evdev::KEY_RIGHTSHIFT, // bit 5
    evdev::KEY_RIGHTALT,   // bit 6
    evdev::KEY_RIGHTMETA,  // bit 7
];

/// Mouse button bitmask to evdev code table (USB HID 1.11 Appendix B.2, byte 0).
const MOUSE_BTN_EVDEV: [u16; 5] = [
    evdev::BTN_LEFT,   // bit 0
    evdev::BTN_RIGHT,  // bit 1
    evdev::BTN_MIDDLE, // bit 2
    evdev::BTN_SIDE,   // bit 3
    evdev::BTN_EXTRA,  // bit 4
];

/// Stateful Classic HID Boot Keyboard report tracker (USB HID 1.11 Appendix B.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootKeyboardState {
    modifiers: u8,
    keys: [u8; 6],
}

impl BootKeyboardState {
    /// Creates a clean state with no keys held.
    pub const fn new() -> Self {
        Self {
            modifiers: 0,
            keys: [0; 6],
        }
    }

    /// Processes an 8-byte Boot Keyboard report (`[modifiers, reserved, k0..k5]`) and returns
    /// the press/release transitions since the previous report.
    ///
    /// Phantom rollover reports (`[0x01; 6]`) are ignored without releasing currently held keys.
    pub fn process_report(&mut self, report: &[u8]) -> Result<Vec<HidEvent>, Error> {
        if report.len() < 8 {
            return Err(Error::BufferTooShort);
        }
        let new_mods = report[0];
        let new_keys: [u8; 6] = [
            report[2], report[3], report[4], report[5], report[6], report[7],
        ];

        // USB HID 1.11 Sec 8.3: ErrorRollOver (0x01 in all 6 slots) means phantom state; ignore.
        if new_keys == [0x01; 6] {
            return Ok(Vec::new());
        }

        let mut events = Vec::new();

        // 1. Modifier transitions
        let changed_mods = self.modifiers ^ new_mods;
        for (bit, &evdev_code) in MODIFIER_EVDEV.iter().enumerate() {
            if changed_mods & (1 << bit) != 0 {
                events.push(HidEvent::Key {
                    code: evdev_code,
                    pressed: (new_mods & (1 << bit)) != 0,
                });
            }
        }

        // 2. Released keys (present in old, absent in new)
        for &old_u in &self.keys {
            if old_u >= 0x04
                && !new_keys.contains(&old_u)
                && let Some(code) = hid_usage_to_evdev(old_u)
            {
                events.push(HidEvent::Key {
                    code,
                    pressed: false,
                });
            }
        }

        // 3. Newly pressed keys (present in new, absent in old)
        for (idx, &new_u) in new_keys.iter().enumerate() {
            // Deduplicate identical usage IDs within the same report.
            if new_u >= 0x04
                && !self.keys.contains(&new_u)
                && !new_keys[..idx].contains(&new_u)
                && let Some(code) = hid_usage_to_evdev(new_u)
            {
                events.push(HidEvent::Key {
                    code,
                    pressed: true,
                });
            }
        }

        self.modifiers = new_mods;
        self.keys = new_keys;
        Ok(events)
    }

    /// Releases all currently held keys/modifiers (e.g., on HID channel disconnect).
    pub fn release_all(&mut self) -> Vec<HidEvent> {
        let mut events = Vec::new();
        for (bit, &evdev_code) in MODIFIER_EVDEV.iter().enumerate() {
            if self.modifiers & (1 << bit) != 0 {
                events.push(HidEvent::Key {
                    code: evdev_code,
                    pressed: false,
                });
            }
        }
        for &u in &self.keys {
            if u >= 0x04
                && let Some(code) = hid_usage_to_evdev(u)
            {
                events.push(HidEvent::Key {
                    code,
                    pressed: false,
                });
            }
        }
        self.modifiers = 0;
        self.keys = [0; 6];
        events
    }
}

/// Stateful Classic HID Boot Mouse report tracker (USB HID 1.11 Appendix B.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BootMouseState {
    buttons: u8,
}

impl BootMouseState {
    /// Creates a clean state with no buttons pressed.
    pub const fn new() -> Self {
        Self { buttons: 0 }
    }

    /// Processes a Boot Mouse report (`[buttons, dx, dy]` or `[buttons, dx, dy, wheel]`).
    pub fn process_report(&mut self, report: &[u8]) -> Result<Vec<HidEvent>, Error> {
        if report.len() < 3 {
            return Err(Error::BufferTooShort);
        }
        let new_buttons = report[0];
        let dx = report[1] as i8;
        let dy = report[2] as i8;
        let wheel = if report.len() >= 4 {
            report[3] as i8
        } else {
            0
        };

        let mut events = Vec::new();
        let changed = self.buttons ^ new_buttons;
        for (bit, &btn_code) in MOUSE_BTN_EVDEV.iter().enumerate() {
            if changed & (1 << bit) != 0 {
                events.push(HidEvent::Button {
                    code: btn_code,
                    pressed: (new_buttons & (1 << bit)) != 0,
                });
            }
        }
        if dx != 0 || dy != 0 {
            events.push(HidEvent::RelMove { dx, dy });
        }
        if wheel != 0 {
            events.push(HidEvent::Wheel(wheel));
        }

        self.buttons = new_buttons;
        Ok(events)
    }

    /// Releases all currently pressed mouse buttons (e.g., on disconnect).
    pub fn release_all(&mut self) -> Vec<HidEvent> {
        let mut events = Vec::new();
        for (bit, &btn_code) in MOUSE_BTN_EVDEV.iter().enumerate() {
            if self.buttons & (1 << bit) != 0 {
                events.push(HidEvent::Button {
                    code: btn_code,
                    pressed: false,
                });
            }
        }
        self.buttons = 0;
        events
    }
}

/// Combined Classic Bluetooth HID Interrupt channel decoder for Boot Keyboard (`0x01`) and Boot
/// Mouse (`0x02`) reports (BT HID Profile v1.1.1, Sec 7.4.9 & Sec 7.5.1 Table 7.12).
#[derive(Debug, Clone, Default)]
pub struct HidBootDecoder {
    pub keyboard: BootKeyboardState,
    pub mouse: BootMouseState,
}

impl HidBootDecoder {
    /// Creates a new decoder with clean keyboard and mouse states.
    pub const fn new() -> Self {
        Self {
            keyboard: BootKeyboardState::new(),
            mouse: BootMouseState::new(),
        }
    }

    /// Decodes one L2CAP payload received on the HID Interrupt channel (`PSM_HID_INTERRUPT = 19`).
    ///
    /// Expects `[0xA1 (DATA|INPUT), report_id, payload...]`:
    /// - `report_id == 0x01`: 8-byte Boot Keyboard report
    /// - `report_id == 0x02`: 3+ byte Boot Mouse report
    pub fn on_interrupt_payload(&mut self, pkt: &[u8]) -> Result<Vec<HidEvent>, Error> {
        if pkt.len() < 2 {
            return Err(Error::BufferTooShort);
        }
        if pkt[0] != trans::DATA_INPUT {
            return Err(Error::InvalidFormat);
        }
        match pkt[1] {
            boot_report_id::KEYBOARD => self.keyboard.process_report(&pkt[2..]),
            boot_report_id::MOUSE => self.mouse.process_report(&pkt[2..]),
            _ => Err(Error::InvalidFormat),
        }
    }

    /// Releases all held keys and mouse buttons.
    pub fn release_all(&mut self) -> Vec<HidEvent> {
        let mut out = self.keyboard.release_all();
        out.extend(self.mouse.release_all());
        out
    }
}
