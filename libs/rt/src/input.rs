//! Input: the event queue (keyboard, tablet, mouse in evdev numbering), device enumeration and
//! a US keyboard layout.
//!
//! ```ignore
//! let q = InputQueue::take_startup().expect("no input");
//! let mut evs = [InputEvent::default(); 64];
//! loop {
//!     q.as_handle().wait(signals::READABLE, None)?;      // or wait_many with other handles
//!     let n = q.read(&mut evs)?;                         // never blocks; 0 = empty
//!     for e in &evs[..n] { /* EV_KEY / EV_ABS / EV_SYN ... */ }
//! }
//! ```

use alloc::vec::Vec;

use vibe_abi::obj;

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::process;
use crate::sys;

pub use vibe_abi::input::*;
pub use vibe_abi::{AbsAxis, InputDeviceInfo, InputEvent, InputQueueInfo};

/// An input queue handle (`obj::INPUT_QUEUE`). Wait for `signals::READABLE`.
#[derive(Debug)]
pub struct InputQueue(Handle);

impl InputQueue {
    pub fn from_handle(h: Handle) -> Self {
        InputQueue(h)
    }

    pub fn into_handle(self) -> Handle {
        self.0
    }

    /// The input queue handle passed at process start.
    pub fn take_startup() -> Option<InputQueue> {
        process::take_startup_handle_of_type(obj::INPUT_QUEUE).map(InputQueue)
    }

    pub fn duplicate(&self, rights: u32) -> Result<InputQueue> {
        self.0.duplicate(rights).map(InputQueue)
    }

    /// Dequeues up to `out.len()` (at most `READ_MAX`) events; `Ok(0)` when empty.
    pub fn read(&self, out: &mut [InputEvent]) -> Result<usize> {
        let n = out.len().min(READ_MAX);
        if n == 0 {
            return Ok(0);
        }
        match sys::input_read(self.0.raw(), &mut out[..n]) {
            Err(Error::SHOULD_WAIT) => Ok(0),
            r => r,
        }
    }

    /// Every input device.
    pub fn devices(&self) -> Result<Vec<InputDeviceInfo>> {
        let mut v = alloc::vec![InputDeviceInfo::empty(); 8];
        loop {
            let total = sys::input_devices(self.0.raw(), &mut v)?;
            if total <= v.len() {
                v.truncate(total);
                return Ok(v);
            }
            v.resize(total, InputDeviceInfo::empty());
        }
    }

    /// Queue depth and overflow statistics.
    pub fn info(&self) -> Result<InputQueueInfo> {
        let mut i = InputQueueInfo::default();
        sys::input_info(self.0.raw(), &mut i)?;
        Ok(i)
    }
}

impl AsHandle for InputQueue {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// Modifier keys currently held (feed every event to [`update`](Self::update)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub caps_lock: bool,
}

impl Modifiers {
    /// Tracks modifier keys; returns true if `e` was one.
    pub fn update(&mut self, e: &InputEvent) -> bool {
        if e.ev_type != EV_KEY || e.value == KEY_REPEAT {
            return false;
        }
        let down = e.value == KEY_PRESSED;
        match e.code {
            KEY_LEFTSHIFT | KEY_RIGHTSHIFT => self.shift = down,
            KEY_LEFTCTRL | KEY_RIGHTCTRL => self.ctrl = down,
            KEY_LEFTALT | KEY_RIGHTALT => self.alt = down,
            KEY_LEFTMETA | 126 => self.meta = down,
            KEY_CAPSLOCK => {
                if down {
                    self.caps_lock = !self.caps_lock;
                }
            }
            _ => return false,
        }
        true
    }
}

/// US layout: the character a key press produces, if any (letters honour Caps Lock).
pub fn char_for_key(code: u16, m: &Modifiers) -> Option<char> {
    const ROW1: &[u8; 13] = b"1234567890-=\x00"; // codes 2..=13
    const ROW1S: &[u8; 13] = b"!@#$%^&*()_+\x00";
    const ROW2: &[u8; 12] = b"qwertyuiop[]"; // 16..=27
    const ROW2S: &[u8; 12] = b"QWERTYUIOP{}";
    const ROW3: &[u8; 12] = b"asdfghjkl;'`"; // 30..=41
    const ROW3S: &[u8; 12] = b"ASDFGHJKL:\"~";
    const ROW4: &[u8; 11] = b"\\zxcvbnm,./"; // 43..=53
    const ROW4S: &[u8; 11] = b"|ZXCVBNM<>?";
    let pick = |lo: &[u8], up: &[u8], i: usize| -> Option<char> {
        let c = lo[i];
        let letter = c.is_ascii_lowercase();
        let shifted = if letter {
            m.shift ^ m.caps_lock
        } else {
            m.shift
        };
        let b = if shifted { up[i] } else { c };
        (b != 0).then_some(b as char)
    };
    match code {
        2..=13 => pick(ROW1, ROW1S, code as usize - 2),
        16..=27 => pick(ROW2, ROW2S, code as usize - 16),
        30..=41 => pick(ROW3, ROW3S, code as usize - 30),
        43..=53 => pick(ROW4, ROW4S, code as usize - 43),
        KEY_SPACE => Some(' '),
        KEY_TAB => Some('\t'),
        KEY_ENTER => Some('\n'),
        _ => None,
    }
}
