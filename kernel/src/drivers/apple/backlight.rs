//! Apple DWI 2-wire display backlight driver (`apple,t7000-dwi-bl` / `apple,dwi-bl`).
//!
//! `blank=<seconds>` sets the idle timeout (default 60); `blank=0` disables it.
//!
//! Register layout from Linux `drivers/video/backlight/apple_dwi_bl.c`:
//! - `0x00` `DWI_BL_CTL`: write `SEND1 | SEND2 | SEND3 | LE_DATA` (`0x71`) to flush command
//! - `0x04` `DWI_BL_CMD`: `(0xa << 28) | (brightness & 0x7ff)` (0..=2047)

use core::time::Duration;

use crate::drivers::input::{InputEvent, ev};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Event, Once, SpinLock};
use crate::{dtb, info, warn};

const DWI_BL_CTL: usize = 0x00;
const DWI_BL_CMD: usize = 0x04;

const DWI_BL_CTL_SEND1: u32 = 1 << 0;
const DWI_BL_CTL_SEND2: u32 = 1 << 4;
const DWI_BL_CTL_SEND3: u32 = 1 << 5;
const DWI_BL_CTL_LE_DATA: u32 = 1 << 6;
const DWI_BL_CTL_SEND: u32 =
    DWI_BL_CTL_SEND1 | DWI_BL_CTL_SEND2 | DWI_BL_CTL_SEND3 | DWI_BL_CTL_LE_DATA;

const DWI_BL_CMD_SET_BRIGHTNESS: u32 = 0xa << 28;
pub const MAX_BRIGHTNESS: u32 = 2047;
const MIN_AWAKE_BRIGHTNESS: u32 = 120;
const DEFAULT_BRIGHTNESS: u32 = MAX_BRIGHTNESS * 2 / 5;

struct Backlight {
    regs: MmioRegion,
}

static BL: Once<Backlight> = Once::new();
// State and hardware writes share this lock: an expired deadline cannot undo a wake.
static STATE: SpinLock<State> = SpinLock::new(State {
    idle: Idle {
        last: 0,
        timeout: 0,
        sleeping: false,
    },
    level: DEFAULT_BRIGHTNESS,
    suppressed: [None; 256],
});
static CHANGED: Event = Event::new();

#[derive(Clone, Copy)]
struct Idle {
    last: u64,
    timeout: u64,
    sleeping: bool,
}

impl Idle {
    // Pure transition: returns whether this input must be consumed to wake the screen.
    fn advance(&mut self, now: u64, input: bool) -> bool {
        if input {
            self.last = now;
            return core::mem::replace(&mut self.sleeping, false);
        }
        if self.timeout != 0 && now.saturating_sub(self.last) >= self.timeout {
            self.sleeping = true;
        }
        false
    }
}

struct State {
    idle: Idle,
    level: u32,
    // A wake gesture is hidden through its key-up and SYN_REPORT, even across batches.
    suppressed: [Option<u16>; 256],
}
const AWAIT_KEY: u16 = u16::MAX;
const RELEASED: u16 = u16::MAX - 1;

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt
        .find_compatible("apple,t7000-dwi-bl")
        .next()
        .or_else(|| fdt.find_compatible("apple,dwi-bl").next())
    else {
        return;
    };
    let Some((pa, len)) = node.reg().next() else {
        warn!("apple-bl: backlight node has no reg");
        return;
    };
    if let Err(e) = super::pmgr::power_on(&node) {
        warn!("apple-bl: power-on failed: {:?}", e);
        return;
    }
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-bl: ioremap {:#x} failed", pa);
        return;
    };
    // Firmware's command register may retain a high level; use the DT default instead.
    let initial = node
        .prop_u32("default-brightness")
        .unwrap_or(DEFAULT_BRIGHTNESS)
        .min(MAX_BRIGHTNESS);
    {
        let mut s = STATE.lock();
        s.level = initial;
        s.idle.sleeping = initial == 0;
        s.idle.last = crate::time::now_ns();
        s.idle.timeout = crate::bootargs::value("blank")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60)
            .saturating_mul(1_000_000_000);
    }
    let _ = BL.set(Backlight { regs });
    write_hw(initial);
    info!(
        "apple-bl: DWI backlight at {:#x} (initial level {})",
        pa, initial
    );
    if let Err(e) = crate::sched::spawn("display-idle", idle_thread) {
        warn!("apple-bl: idle thread failed: {:?}", e);
    }
}

pub fn available() -> bool {
    BL.get().is_some()
}

fn write_hw(level: u32) {
    let Some(bl) = BL.get() else { return };
    let v = level.min(MAX_BRIGHTNESS);
    bl.regs.write32(DWI_BL_CMD, DWI_BL_CMD_SET_BRIGHTNESS | v);
    bl.regs.write32(DWI_BL_CTL, DWI_BL_CTL_SEND);
}

/// Sets backlight brightness (`0..=2047`). Non-zero wakes the screen if sleeping.
pub fn set_brightness(level: u32) {
    let mut s = STATE.lock();
    set_level(&mut s, level);
}

fn set_level(s: &mut State, level: u32) {
    let v = level.min(MAX_BRIGHTNESS);
    s.idle.sleeping = v == 0;
    s.idle.last = crate::time::now_ns();
    if v != 0 {
        s.level = v;
    }
    write_hw(v);
    CHANGED.set();
}

/// Steps brightness by `delta`, keeping the screen readable (`MIN_AWAKE_BRIGHTNESS..=MAX_BRIGHTNESS`).
pub fn step_brightness(delta: i32) {
    if !available() {
        return;
    }
    let mut s = STATE.lock();
    let cur = s.level as i32;
    let next = (cur + delta).clamp(MIN_AWAKE_BRIGHTNESS as i32, MAX_BRIGHTNESS as i32) as u32;
    set_level(&mut s, next);
    info!("apple-bl: brightness -> {}/{}", next, MAX_BRIGHTNESS);
}

/// Toggles display sleep (backlight off / restored to saved level).
pub fn toggle_sleep() {
    if !available() {
        return;
    }
    let mut s = STATE.lock();
    let level = if s.idle.sleeping {
        s.level.max(MIN_AWAKE_BRIGHTNESS)
    } else {
        0
    };
    set_level(&mut s, level);
}

fn idle_thread() {
    loop {
        let delay = {
            let mut s = STATE.lock();
            CHANGED.reset();
            let now = crate::time::now_ns();
            let was_sleeping = s.idle.sleeping;
            s.idle.advance(now, false);
            if !was_sleeping && s.idle.sleeping {
                write_hw(0);
            }
            if s.idle.sleeping || s.idle.timeout == 0 {
                None
            } else {
                Some(Duration::from_nanos(
                    s.idle
                        .timeout
                        .saturating_sub(now.saturating_sub(s.idle.last)),
                ))
            }
        };
        match delay {
            Some(d) => {
                CHANGED.wait_timeout(d);
            }
            None => CHANGED.wait(),
        }
    }
}

/// IRQ-safe; no timer work is done here. Returns false for a wake gesture.
pub fn filter_input(e: &InputEvent) -> bool {
    if !available() {
        return true;
    }
    let mut s = STATE.lock();
    let activity = matches!(e.ev_type, ev::EV_KEY | ev::EV_ABS | ev::EV_REL);
    let suppressed = s.suppressed[e.device as usize].is_some();
    if suppressed && activity {
        s.idle.last = crate::time::now_ns();
    }
    if !suppressed && activity && s.idle.advance(crate::time::now_ns(), true) {
        write_hw(s.level.max(MIN_AWAKE_BRIGHTNESS));
        s.suppressed[e.device as usize] = Some(AWAIT_KEY);
        CHANGED.set();
    }
    consume_gesture(&mut s.suppressed[e.device as usize], e)
}

pub(super) fn suppress_until_release(device: u8, code: u16) {
    STATE.lock().suppressed[device as usize] = Some(code);
}

fn consume_gesture(slot: &mut Option<u16>, e: &InputEvent) -> bool {
    let Some(code) = *slot else { return true };
    if e.ev_type == ev::EV_KEY {
        if e.value != 0 && code == AWAIT_KEY {
            *slot = Some(e.code);
        } else if e.value == 0 && (code == e.code || code == AWAIT_KEY) {
            *slot = Some(RELEASED);
        }
    }
    if e.ev_type == ev::EV_SYN
        && e.code == ev::SYN_REPORT
        && matches!(*slot, Some(AWAIT_KEY | RELEASED))
    {
        *slot = None;
    }
    false
}

crate::ktest!(
    fn idle_timeout_state_machine() {
        let mut s = Idle {
            last: 10,
            timeout: 60,
            sleeping: false,
        };
        assert!(!s.advance(69, false));
        assert!(!s.sleeping);
        s.advance(70, false);
        assert!(s.sleeping);
        s.advance(70, false);
        assert!(s.sleeping);
        assert!(s.advance(71, true));
        assert!(!s.sleeping);
        assert!(!s.advance(72, true));
        s.advance(131, false);
        assert!(!s.sleeping);
        s.advance(132, false);
        assert!(s.sleeping);
        s.advance(133, true);
        s.timeout = 0;
        s.advance(u64::MAX, false);
        assert!(!s.sleeping);
    }
);

crate::ktest!(
    fn wake_gesture_is_consumed_through_release() {
        let mut slot = Some(AWAIT_KEY);
        let mut e = InputEvent {
            ev_type: ev::EV_ABS,
            ..InputEvent::default()
        };
        assert!(!consume_gesture(&mut slot, &e));
        e.ev_type = ev::EV_KEY;
        e.code = ev::BTN_LEFT;
        e.value = 1;
        assert!(!consume_gesture(&mut slot, &e));
        let syn = InputEvent {
            ev_type: ev::EV_SYN,
            code: ev::SYN_REPORT,
            ..InputEvent::default()
        };
        assert!(!consume_gesture(&mut slot, &syn));
        assert_eq!(slot, Some(ev::BTN_LEFT));
        e.value = 0;
        assert!(!consume_gesture(&mut slot, &e));
        assert!(!consume_gesture(&mut slot, &syn));
        assert_eq!(slot, None);
        e.value = 1;
        assert!(consume_gesture(&mut slot, &e));
        // A movement-only wake packet must not suppress a later, separate click.
        slot = Some(AWAIT_KEY);
        assert!(!consume_gesture(&mut slot, &syn));
        assert!(consume_gesture(&mut slot, &e));
        // The power button's own release must be hidden after manual sleep.
        slot = Some(0x74);
        e.code = 0x74;
        e.value = 0;
        assert!(!consume_gesture(&mut slot, &e));
        assert!(!consume_gesture(&mut slot, &syn));
        assert_eq!(slot, None);
    }
);
