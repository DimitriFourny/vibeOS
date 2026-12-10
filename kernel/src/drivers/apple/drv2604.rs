//! TI DRV2604 / DRV2604L haptic driver on I2C1 (`ti,drv2604`) for iPhone 6 (`n61`).
//!
//! Register map and auto-calibration procedure follow TI's public DRV2604 datasheet (SLOS854).
//! Linux `drivers/input/misc/drv260x.c` is GPL: only public DT binding facts are used here.
//!
//! Actuator mode selection from device-tree properties:
//! - DT `mode = <0x00>` + `library-sel = <0x06>` (LRA waveform library; `1..=5` are ERM libraries
//!   A..E) imply **LRA closed-loop** mode: `FEEDBACK_CTRL.N_ERM_LRA = 1` (LRA) and
//!   `CONTROL3.LRA_OPEN_LOOP = 0` (closed-loop).
//! - DT `mode = <0x01>` selects **ERM closed-loop** (`N_ERM_LRA = 0`, `ERM_OPEN_LOOP = 0`).
//! - DT `mode = <0x02>` selects **LRA open-loop / no-cal** (`N_ERM_LRA = 1`, `LRA_OPEN_LOOP = 1`).
//!
//! All register scaling uses pure integer arithmetic (no `f32`/`f64` in the kernel).

use core::time::Duration;

use vibe_fdt::{Fdt, Node};

use super::pinctrl;
use crate::sync::{Event, Once, SpinLock};
use crate::time::Instant;
use crate::{bootargs, dtb, info, sched, warn};

const I2C_COMPATIBLES: &[&str] = &["apple,t7000-i2c", "apple,i2c"];
const DRV_COMPATIBLE: &str = "ti,drv2604";

// TI DRV2604 / DRV2604L registers (SLOS854).
const REG_STATUS: u8 = 0x00;
const DEV_ID_SHIFT: u8 = 5;
const DEV_ID_MASK: u8 = 0x07;
const DEV_ID_DRV2604: u8 = 4;
const DEV_ID_DRV2604L: u8 = 6;
const STATUS_DIAG_RESULT: u8 = 1 << 3;

const REG_MODE: u8 = 0x01;
const MODE_INT_TRIG: u8 = 0x00;
const MODE_RTP: u8 = 0x05;
const MODE_AUTOCAL: u8 = 0x07;
const MODE_STANDBY: u8 = 0x40;

const REG_RTP_INPUT: u8 = 0x02;
const REG_LIBRARY_SEL: u8 = 0x03;
const REG_GO: u8 = 0x0C;
const GO_BIT: u8 = 0x01;

const REG_RATED_VOLTAGE: u8 = 0x16;
const REG_OD_CLAMP: u8 = 0x17;
const REG_ACAL_COMP: u8 = 0x18;
const REG_ACAL_BEMF: u8 = 0x19;
const REG_FEEDBACK_CTRL: u8 = 0x1A;
const FB_N_ERM_LRA: u8 = 1 << 7;

const REG_CONTROL1: u8 = 0x1B;
const REG_CONTROL2: u8 = 0x1C;
const REG_CONTROL3: u8 = 0x1D;
const CTRL3_LRA_OPEN_LOOP: u8 = 1 << 0;
const CTRL3_DATA_FORMAT_RTP: u8 = 1 << 3;
const CTRL3_ERM_OPEN_LOOP: u8 = 1 << 5;

const REG_LRA_PERIOD: u8 = 0x22;

/// Minimum time to hold `EN` high before the first I2C transaction (SLOS854 t_start >= 250 us).
const ENABLE_SETTLE_MS: u64 = 2;
/// Auto-calibration poll interval and timeout (200 * 10 ms = 2000 ms).
const AUTOCAL_POLL_MS: u64 = 10;
const AUTOCAL_MAX_POLLS: usize = 200;

/// Public API bounds and Home-button tick defaults.
const MAX_PULSE_MS: u32 = 500;
const MAX_RTP_STRENGTH: u8 = 127;
const HOME_PULSE_MS: u32 = 15;
const HOME_PULSE_STRENGTH: u8 = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActuatorMode {
    LraClosed,
    ErmClosed,
    LraOpen,
}

impl ActuatorMode {
    fn from_dt(mode: u32) -> Option<Self> {
        match mode {
            0 => Some(Self::LraClosed),
            1 => Some(Self::ErmClosed),
            2 => Some(Self::LraOpen),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::LraClosed => "LRA closed-loop",
            Self::ErmClosed => "ERM closed-loop",
            Self::LraOpen => "LRA open-loop",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GpioSpec {
    phandle: u32,
    pin: u32,
    active_low: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrvConfig {
    addr: u8,
    enable_gpio: Option<GpioSpec>,
    mode: ActuatorMode,
    library_sel: u8,
    rated_mv: u32,
    overdrive_mv: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AutocalResult {
    completed: bool,
    status: u8,
    comp: u8,
    bemf: u8,
    feedback_ctrl: u8,
    lra_period: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProbeResult {
    dev_id: u8,
    rated_reg: u8,
    od_reg: u8,
    autocal: Option<AutocalResult>,
}

trait RegBus {
    fn read_reg(&mut self, reg: u8) -> Option<u8>;
    fn write_reg(&mut self, reg: u8, val: u8) -> bool;
}

struct I2c1Bus {
    addr: u8,
}

impl RegBus for I2c1Bus {
    fn read_reg(&mut self, reg: u8) -> Option<u8> {
        super::i2c::read_reg8_i2c1(self.addr, reg)
    }

    fn write_reg(&mut self, reg: u8, val: u8) -> bool {
        super::i2c::write_reg8_i2c1(self.addr, reg, val)
    }
}

struct DrvState {
    addr: u8,
    haptics_on: bool,
}

#[derive(Clone, Copy)]
struct PulseReq {
    strength: u8,
    deadline: Instant,
    active: bool,
}

static DRV: Once<DrvState> = Once::new();
static REQ: SpinLock<PulseReq> = SpinLock::new(PulseReq {
    strength: 0,
    deadline: Instant::from_nanos(0),
    active: false,
});
static WAKE: Event = Event::new();

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn is_enabled(node: &Node<'_>) -> bool {
    node.prop_str("status")
        .is_none_or(|s| s == "okay" || s == "ok")
}

/// Computes `RATED_VOLTAGE` (`0x16`) from millivolts (SLOS854 §8.5.2, integer rounded).
const fn rated_voltage_reg(mode: ActuatorMode, mv: u32) -> u8 {
    let raw = match mode {
        // LRA closed-loop: 20.58 mV/LSB -> round(mv / 20.58)
        ActuatorMode::LraClosed | ActuatorMode::LraOpen => {
            (mv as u64 * 100 + 1029) / 2058
        }
        // ERM closed-loop: 21.18 mV/LSB -> round(mv / 21.18)
        ActuatorMode::ErmClosed => (mv as u64 * 100 + 1059) / 2118,
    };
    if raw > 255 { 255 } else { raw as u8 }
}

/// Computes `OD_CLAMP` (`0x17`) from millivolts (SLOS854 §8.5.2, integer rounded).
const fn od_clamp_reg(mode: ActuatorMode, mv: u32) -> u8 {
    let raw = match mode {
        // LRA closed-loop: 21.22 mV/LSB -> round(mv / 21.22)
        ActuatorMode::LraClosed | ActuatorMode::LraOpen => {
            (mv as u64 * 100 + 1061) / 2122
        }
        // ERM closed-loop: 21.33 mV/LSB -> round(mv / 21.33)
        ActuatorMode::ErmClosed => (mv as u64 * 100 + 1066) / 2133,
    };
    if raw > 255 { 255 } else { raw as u8 }
}

fn parse_drv_node(node: &Node<'_>) -> Option<DrvConfig> {
    let Some((addr_u64, _)) = node.reg().next() else {
        warn!("apple-drv2604: node {} missing reg", node.name());
        return None;
    };
    let Ok(addr) = u8::try_from(addr_u64) else {
        warn!("apple-drv2604: invalid I2C address {:#x}", addr_u64);
        return None;
    };
    if addr > 0x7f {
        warn!("apple-drv2604: invalid 7-bit I2C address {:#x}", addr);
        return None;
    }

    let enable_gpio = if let Some(gpios) = node.prop("enable-gpios") {
        let (Some(phandle), Some(pin), Some(flags)) =
            (be32(gpios, 0), be32(gpios, 4), be32(gpios, 8))
        else {
            warn!("apple-drv2604: malformed enable-gpios");
            return None;
        };
        Some(GpioSpec {
            phandle,
            pin,
            active_low: (flags & 1) != 0,
        })
    } else {
        None
    };

    let Some(mode_raw) = node.prop_u32("mode") else {
        warn!("apple-drv2604: missing mode property");
        return None;
    };
    let Some(mode) = ActuatorMode::from_dt(mode_raw) else {
        warn!("apple-drv2604: unsupported DT mode {}", mode_raw);
        return None;
    };
    let Some(lib_raw) = node.prop_u32("library-sel") else {
        warn!("apple-drv2604: missing library-sel property");
        return None;
    };
    if lib_raw > 6 {
        warn!("apple-drv2604: unsupported library-sel {}", lib_raw);
        return None;
    }
    let Some(rated_mv) = node.prop_u32("vib-rated-mv") else {
        warn!("apple-drv2604: missing vib-rated-mv property");
        return None;
    };
    let Some(overdrive_mv) = node.prop_u32("vib-overdrive-mv") else {
        warn!("apple-drv2604: missing vib-overdrive-mv property");
        return None;
    };

    Some(DrvConfig {
        addr,
        enable_gpio,
        mode,
        library_sel: lib_raw as u8,
        rated_mv,
        overdrive_mv,
    })
}

fn discover_from_fdt(fdt: &Fdt<'_>) -> Option<DrvConfig> {
    for i2c_node in fdt
        .nodes()
        .filter(|n| is_enabled(n) && I2C_COMPATIBLES.iter().any(|c| n.is_compatible(c)))
    {
        for child in i2c_node
            .children()
            .filter(|n| is_enabled(n) && n.is_compatible(DRV_COMPATIBLE))
        {
            if let Some(cfg) = parse_drv_node(&child) {
                return Some(cfg);
            }
        }
    }
    None
}

fn probe_and_configure<B: RegBus>(
    bus: &mut B,
    cfg: &DrvConfig,
    run_cal: bool,
    mut sleep_ms: impl FnMut(u64),
) -> Option<ProbeResult> {
    let Some(status) = bus.read_reg(REG_STATUS) else {
        warn!(
            "apple-drv2604: no answer at I2C1 {:#04x}",
            cfg.addr
        );
        return None;
    };
    let dev_id = (status >> DEV_ID_SHIFT) & DEV_ID_MASK;
    if dev_id != DEV_ID_DRV2604 && dev_id != DEV_ID_DRV2604L {
        warn!(
            "apple-drv2604: unexpected device ID {} (status {:#04x}) at {:#04x}: refusing",
            dev_id, status, cfg.addr
        );
        return None;
    }

    // Exit standby before configuring registers.
    if !bus.write_reg(REG_MODE, MODE_INT_TRIG) {
        return None;
    }

    let fb = bus.read_reg(REG_FEEDBACK_CTRL)?;
    let fb_new = match cfg.mode {
        ActuatorMode::LraClosed | ActuatorMode::LraOpen => fb | FB_N_ERM_LRA,
        ActuatorMode::ErmClosed => fb & !FB_N_ERM_LRA,
    };
    if !bus.write_reg(REG_FEEDBACK_CTRL, fb_new) {
        return None;
    }
    if !bus.write_reg(REG_LIBRARY_SEL, cfg.library_sel) {
        return None;
    }

    let rated_reg = rated_voltage_reg(cfg.mode, cfg.rated_mv);
    let od_reg = od_clamp_reg(cfg.mode, cfg.overdrive_mv);
    if !bus.write_reg(REG_RATED_VOLTAGE, rated_reg) || !bus.write_reg(REG_OD_CLAMP, od_reg) {
        return None;
    }

    let ctrl3 = bus.read_reg(REG_CONTROL3)?;
    // Select signed RTP format (0..=127) and configured closed/open-loop mode.
    let ctrl3_new = match cfg.mode {
        ActuatorMode::LraClosed => ctrl3 & !(CTRL3_DATA_FORMAT_RTP | CTRL3_LRA_OPEN_LOOP),
        ActuatorMode::LraOpen => (ctrl3 & !CTRL3_DATA_FORMAT_RTP) | CTRL3_LRA_OPEN_LOOP,
        ActuatorMode::ErmClosed => {
            ctrl3 & !(CTRL3_DATA_FORMAT_RTP | CTRL3_LRA_OPEN_LOOP | CTRL3_ERM_OPEN_LOOP)
        }
    };
    if !bus.write_reg(REG_CONTROL3, ctrl3_new) {
        return None;
    }

    let autocal = if run_cal {
        if !bus.write_reg(REG_MODE, MODE_AUTOCAL) || !bus.write_reg(REG_GO, GO_BIT) {
            return None;
        }
        let mut completed = false;
        for _ in 0..AUTOCAL_MAX_POLLS {
            sleep_ms(AUTOCAL_POLL_MS);
            if let Some(go) = bus.read_reg(REG_GO)
                && (go & GO_BIT) == 0
            {
                completed = true;
                break;
            }
        }
        let cal_status = bus.read_reg(REG_STATUS)?;
        let comp = bus.read_reg(REG_ACAL_COMP)?;
        let bemf = bus.read_reg(REG_ACAL_BEMF)?;
        let fb_after = bus.read_reg(REG_FEEDBACK_CTRL)?;
        let lra_period = bus.read_reg(REG_LRA_PERIOD)?;
        Some(AutocalResult {
            completed,
            status: cal_status,
            comp,
            bemf,
            feedback_ctrl: fb_after,
            lra_period,
        })
    } else {
        None
    };

    if !bus.write_reg(REG_RTP_INPUT, 0) || !bus.write_reg(REG_MODE, MODE_STANDBY) {
        return None;
    }

    Some(ProbeResult {
        dev_id,
        rated_reg,
        od_reg,
        autocal,
    })
}

const fn clamp_pulse_args(duration_ms: u32, strength: u8) -> Option<(u32, u8)> {
    if duration_ms == 0 || strength == 0 {
        return None;
    }
    let dur = if duration_ms > MAX_PULSE_MS {
        MAX_PULSE_MS
    } else {
        duration_ms
    };
    let amp = if strength > MAX_RTP_STRENGTH {
        MAX_RTP_STRENGTH
    } else {
        strength
    };
    Some((dur, amp))
}

fn apply_pulse_step<B: RegBus>(
    bus: &mut B,
    req: &mut PulseReq,
    chip_on: &mut bool,
    cur_amp: &mut u8,
    now: Instant,
) -> Option<Duration> {
    if req.active && now >= req.deadline {
        req.active = false;
    }
    if req.active {
        if !*chip_on {
            if !bus.write_reg(REG_MODE, MODE_RTP) {
                req.active = false;
                return None;
            }
            *chip_on = true;
        }
        if *cur_amp != req.strength {
            if bus.write_reg(REG_RTP_INPUT, req.strength) {
                *cur_amp = req.strength;
            } else {
                let _ = bus.write_reg(REG_MODE, MODE_STANDBY);
                *chip_on = false;
                *cur_amp = 0;
                req.active = false;
                return None;
            }
        }
        Some(req.deadline.saturating_duration_since(now))
    } else {
        if *chip_on {
            let _ = bus.write_reg(REG_RTP_INPUT, 0);
            let _ = bus.write_reg(REG_MODE, MODE_STANDBY);
            *cur_amp = 0;
            *chip_on = false;
        }
        None
    }
}

fn worker_thread() {
    let Some(drv) = DRV.get() else {
        return;
    };
    let mut bus = I2c1Bus { addr: drv.addr };
    let mut chip_on = false;
    let mut cur_amp = 0u8;

    loop {
        WAKE.reset();
        let now = Instant::now();
        // Copy request under the spinlock so I2C mutex sleeps run outside REQ.
        let mut req_copy = {
            let mut req = REQ.lock();
            if req.active && now >= req.deadline {
                req.active = false;
            }
            *req
        };
        let wait_dur = apply_pulse_step(&mut bus, &mut req_copy, &mut chip_on, &mut cur_amp, now);
        if !req_copy.active {
            let mut req = REQ.lock();
            if req.deadline <= now {
                req.active = false;
            }
        }
        match wait_dur {
            Some(d) => {
                WAKE.wait_timeout(d);
            }
            None => WAKE.wait(),
        }
    }
}

/// Discovers and configures the TI DRV2604 haptic driver on I2C1, then parks it in standby.
pub fn init() {
    let Some(cfg) = discover_from_fdt(dtb::get()) else {
        return;
    };

    if let Some(gpio) = cfg.enable_gpio {
        if !pinctrl::is_this_controller(gpio.phandle) {
            warn!(
                "apple-drv2604: enable-gpios phandle {:#x} is not SoC pinctrl",
                gpio.phandle
            );
            return;
        }
        pinctrl::set_output(gpio.pin, !gpio.active_low);
        sched::sleep(Duration::from_millis(ENABLE_SETTLE_MS));
    }

    let run_cal = bootargs::value("hapticcal") == Some("1");
    let mut bus = I2c1Bus { addr: cfg.addr };
    let Some(res) = probe_and_configure(&mut bus, &cfg, run_cal, |ms| {
        sched::sleep(Duration::from_millis(ms));
    }) else {
        if let Some(gpio) = cfg.enable_gpio {
            pinctrl::set_output(gpio.pin, gpio.active_low);
        }
        return;
    };

    if let Some(cal) = res.autocal {
        if !cal.completed {
            warn!("apple-drv2604: auto-calibration timed out");
        }
        let diag_ok = (cal.status & STATUS_DIAG_RESULT) == 0;
        info!(
            "apple-drv2604: autocal {} status={:#04x} diag={} comp={:#04x} bemf={:#04x} fb={:#04x} lra_period={:#04x}",
            if cal.completed { "done" } else { "timeout" },
            cal.status,
            if diag_ok { "ok" } else { "fail" },
            cal.comp,
            cal.bemf,
            cal.feedback_ctrl,
            cal.lra_period
        );
    }

    let haptics_on = bootargs::value("haptics") == Some("on");
    let _ = DRV.set(DrvState {
        addr: cfg.addr,
        haptics_on,
    });
    if let Err(e) = sched::spawn("apple-drv2604", worker_thread) {
        warn!("apple-drv2604: worker thread failed: {:?}", e);
        return;
    }

    let part = if res.dev_id == DEV_ID_DRV2604L {
        "DRV2604L"
    } else {
        "DRV2604"
    };
    info!(
        "apple-drv2604: {} at I2C1 {:#04x} ({}, lib {}, rated {}mV->{:#04x}, od {}mV->{:#04x}, standby, haptics={})",
        part,
        cfg.addr,
        cfg.mode.name(),
        cfg.library_sel,
        cfg.rated_mv,
        res.rated_reg,
        cfg.overdrive_mv,
        res.od_reg,
        if haptics_on { "on" } else { "off" }
    );
}

/// Requests a non-blocking RTP haptic pulse (`duration_ms` in `1..=500`, `strength` in `0..=127`).
///
/// Safe to call from IRQ context and while holding spinlocks. The worker thread drives the chip
/// over I2C1 and returns it to standby once `duration_ms` elapses.
pub fn pulse(duration_ms: u32, strength: u8) {
    if DRV.get().is_none() {
        return;
    }
    let Some((dur, amp)) = clamp_pulse_args(duration_ms, strength) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(dur as u64);
    {
        let mut req = REQ.lock();
        req.strength = amp;
        req.deadline = deadline;
        req.active = true;
    }
    WAKE.set();
}

/// Triggers a short tactile tick on Home button press when `haptics=on` is set.
///
/// Non-blocking and safe to call while `buttons.rs` holds its spinlock.
pub fn on_home_press() {
    let Some(drv) = DRV.get() else {
        return;
    };
    if drv.haptics_on {
        pulse(HOME_PULSE_MS, HOME_PULSE_STRENGTH);
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    struct FakeDrv2604 {
        regs: [u8; 256],
        writes: Vec<(u8, u8)>,
        go_polls_until_clear: usize,
        fail_status_read: bool,
    }

    impl FakeDrv2604 {
        fn new(dev_id: u8) -> Self {
            let mut regs = [0u8; 256];
            regs[REG_STATUS as usize] = (dev_id & DEV_ID_MASK) << DEV_ID_SHIFT;
            regs[REG_MODE as usize] = MODE_STANDBY;
            regs[REG_LIBRARY_SEL as usize] = 0x01;
            regs[REG_FEEDBACK_CTRL as usize] = 0x36;
            regs[REG_CONTROL1 as usize] = 0x93;
            regs[REG_CONTROL2 as usize] = 0xF5;
            regs[REG_CONTROL3 as usize] = 0xA0;
            Self {
                regs,
                writes: Vec::new(),
                go_polls_until_clear: 0,
                fail_status_read: false,
            }
        }
    }

    impl RegBus for FakeDrv2604 {
        fn read_reg(&mut self, reg: u8) -> Option<u8> {
            if self.fail_status_read && reg == REG_STATUS {
                return None;
            }
            if reg == REG_GO && (self.regs[REG_GO as usize] & GO_BIT) != 0 {
                if self.go_polls_until_clear > 0 {
                    self.go_polls_until_clear -= 1;
                }
                if self.go_polls_until_clear == 0 {
                    self.regs[REG_GO as usize] &= !GO_BIT;
                }
            }
            Some(self.regs[reg as usize])
        }

        fn write_reg(&mut self, reg: u8, val: u8) -> bool {
            self.regs[reg as usize] = val;
            self.writes.push((reg, val));
            true
        }
    }

    fn n61_cfg() -> DrvConfig {
        DrvConfig {
            addr: 0x5a,
            enable_gpio: Some(GpioSpec {
                phandle: 1,
                pin: 76,
                active_low: false,
            }),
            mode: ActuatorMode::LraClosed,
            library_sel: 6,
            rated_mv: 1800,
            overdrive_mv: 2000,
        }
    }

    crate::ktest!(
        fn drv2604_probe_and_reject_wrong_id() {
            let cfg = n61_cfg();

            // DRV2604 (dev_id = 4) probes and configures LRA closed-loop, then parks in standby.
            let mut drv = FakeDrv2604::new(DEV_ID_DRV2604);
            let res = probe_and_configure(&mut drv, &cfg, false, |_| {}).unwrap();
            assert_eq!(res.dev_id, DEV_ID_DRV2604);
            assert_eq!(res.rated_reg, 87);
            assert_eq!(res.od_reg, 94);
            assert_eq!(drv.regs[REG_FEEDBACK_CTRL as usize], 0x36 | FB_N_ERM_LRA);
            assert_eq!(drv.regs[REG_LIBRARY_SEL as usize], 6);
            assert_eq!(drv.regs[REG_RATED_VOLTAGE as usize], 87);
            assert_eq!(drv.regs[REG_OD_CLAMP as usize], 94);
            assert_eq!(
                drv.regs[REG_CONTROL3 as usize]
                    & (CTRL3_DATA_FORMAT_RTP | CTRL3_LRA_OPEN_LOOP),
                0
            );
            assert_eq!(drv.regs[REG_RTP_INPUT as usize], 0);
            assert_eq!(drv.regs[REG_MODE as usize], MODE_STANDBY);

            // DRV2604L (dev_id = 6) is also accepted.
            let mut drvl = FakeDrv2604::new(DEV_ID_DRV2604L);
            assert!(probe_and_configure(&mut drvl, &cfg, false, |_| {}).is_some());

            // ERM closed-loop (mode = 1) clears N_ERM_LRA and uses ERM voltage formulas.
            let erm_cfg = DrvConfig {
                mode: ActuatorMode::ErmClosed,
                library_sel: 1,
                rated_mv: 3000,
                overdrive_mv: 3300,
                ..cfg
            };
            let mut erm = FakeDrv2604::new(DEV_ID_DRV2604);
            erm.regs[REG_FEEDBACK_CTRL as usize] |= FB_N_ERM_LRA;
            let erm_res = probe_and_configure(&mut erm, &erm_cfg, false, |_| {}).unwrap();
            assert_eq!(erm_res.rated_reg, 142);
            assert_eq!(erm_res.od_reg, 155);
            assert_eq!(erm.regs[REG_FEEDBACK_CTRL as usize] & FB_N_ERM_LRA, 0);
            assert_eq!(erm.regs[REG_CONTROL3 as usize] & CTRL3_ERM_OPEN_LOOP, 0);

            // LRA open-loop (mode = 2) sets CTRL3_LRA_OPEN_LOOP.
            let ol_cfg = DrvConfig {
                mode: ActuatorMode::LraOpen,
                ..cfg
            };
            let mut ol = FakeDrv2604::new(DEV_ID_DRV2604);
            assert!(probe_and_configure(&mut ol, &ol_cfg, false, |_| {}).is_some());
            assert_ne!(ol.regs[REG_CONTROL3 as usize] & CTRL3_LRA_OPEN_LOOP, 0);

            // Reject non-DRV2604 IDs (e.g., DRV2605 = 3, DRV2605L = 7, 0) with zero writes.
            for bad_id in [0u8, 3, 5, 7] {
                let mut bad = FakeDrv2604::new(bad_id);
                assert!(probe_and_configure(&mut bad, &cfg, false, |_| {}).is_none());
                assert!(bad.writes.is_empty());
            }

            // Reject missing device (I2C NACK on STATUS).
            let mut missing = FakeDrv2604::new(DEV_ID_DRV2604);
            missing.fail_status_read = true;
            assert!(probe_and_configure(&mut missing, &cfg, false, |_| {}).is_none());
            assert!(missing.writes.is_empty());
        }
    );

    crate::ktest!(
        fn drv2604_rtp_pulse_and_bounds() {
            assert_eq!(clamp_pulse_args(0, 96), None);
            assert_eq!(clamp_pulse_args(15, 0), None);
            assert_eq!(clamp_pulse_args(15, 96), Some((15, 96)));
            assert_eq!(clamp_pulse_args(900, 255), Some((500, 127)));
            assert_eq!(rated_voltage_reg(ActuatorMode::LraClosed, 10_000), 255);
            assert_eq!(od_clamp_reg(ActuatorMode::LraClosed, 10_000), 255);

            // Safe no-op on QEMU when DRV is not initialized.
            pulse(15, 96);
            on_home_press();

            let mut drv = FakeDrv2604::new(DEV_ID_DRV2604);
            assert!(probe_and_configure(&mut drv, &n61_cfg(), false, |_| {}).is_some());
            drv.writes.clear();

            let t0 = Instant::from_nanos(1_000_000_000);
            let (dur, amp) = clamp_pulse_args(800, 200).unwrap();
            let mut req = PulseReq {
                strength: amp,
                deadline: t0 + Duration::from_millis(dur as u64),
                active: true,
            };
            let mut chip_on = false;
            let mut cur_amp = 0u8;

            // Start pulse: wakes from standby into RTP mode and writes clamped strength 127.
            let rem = apply_pulse_step(&mut drv, &mut req, &mut chip_on, &mut cur_amp, t0);
            assert_eq!(rem, Some(Duration::from_millis(500)));
            assert!(chip_on);
            assert_eq!(cur_amp, 127);
            assert_eq!(drv.regs[REG_MODE as usize], MODE_RTP);
            assert_eq!(drv.regs[REG_RTP_INPUT as usize], 127);

            // Deadline reached: zeros RTP_INPUT and returns to standby.
            let t_end = t0 + Duration::from_millis(500);
            let rem_end =
                apply_pulse_step(&mut drv, &mut req, &mut chip_on, &mut cur_amp, t_end);
            assert_eq!(rem_end, None);
            assert!(!chip_on);
            assert!(!req.active);
            assert_eq!(cur_amp, 0);
            assert_eq!(drv.regs[REG_RTP_INPUT as usize], 0);
            assert_eq!(drv.regs[REG_MODE as usize], MODE_STANDBY);
        }
    );

    crate::ktest!(
        fn drv2604_autocal() {
            let mut drv = FakeDrv2604::new(DEV_ID_DRV2604);
            drv.go_polls_until_clear = 3;
            drv.regs[REG_ACAL_COMP as usize] = 0x0d;
            drv.regs[REG_ACAL_BEMF as usize] = 0x6b;
            drv.regs[REG_LRA_PERIOD as usize] = 0x20;

            let mut sleeps = Vec::new();
            let res =
                probe_and_configure(&mut drv, &n61_cfg(), true, |ms| sleeps.push(ms)).unwrap();
            let cal = res.autocal.unwrap();
            assert!(cal.completed);
            assert_eq!(sleeps.len(), 3);
            assert!(sleeps.iter().all(|&ms| ms == AUTOCAL_POLL_MS));
            assert_eq!(cal.comp, 0x0d);
            assert_eq!(cal.bemf, 0x6b);
            assert_eq!(cal.lra_period, 0x20);
            assert!(drv.writes.contains(&(REG_MODE, MODE_AUTOCAL)));
            assert!(drv.writes.contains(&(REG_GO, GO_BIT)));
            assert_eq!(drv.regs[REG_RTP_INPUT as usize], 0);
            assert_eq!(drv.regs[REG_MODE as usize], MODE_STANDBY);

            // Timeout case when GO never clears: bounded polling, still parks in standby.
            let mut stuck = FakeDrv2604::new(DEV_ID_DRV2604);
            stuck.go_polls_until_clear = usize::MAX;
            let mut stuck_sleeps = 0usize;
            let res2 =
                probe_and_configure(&mut stuck, &n61_cfg(), true, |_| stuck_sleeps += 1).unwrap();
            assert!(!res2.autocal.unwrap().completed);
            assert_eq!(stuck_sleeps, AUTOCAL_MAX_POLLS);
            assert_eq!(stuck.regs[REG_MODE as usize], MODE_STANDBY);
        }
    );

    crate::ktest!(
        fn drv2604_dt_parse() {
            use vibe_fdt::tree::{Tree, TreeNode, cells, reg};

            let make_tree = || {
                let mut tree = Tree::default();
                tree.root.set_u32("#address-cells", 2);
                tree.root.set_u32("#size-cells", 2);

                let mut soc = TreeNode::new("soc");
                soc.set_u32("#address-cells", 2);
                soc.set_u32("#size-cells", 2);

                let mut pinctrl = TreeNode::new("pinctrl@20f100000");
                pinctrl.set_str("compatible", "apple,t7000-pinctrl");
                pinctrl.set_u32("phandle", 7);

                let mut i2c1 = TreeNode::new("i2c@20a111000");
                i2c1.set_prop("compatible", b"apple,t7000-i2c\0apple,i2c\0");
                i2c1.set_prop("reg", &reg(2, 2, &[(0x2_0a11_1000, 0x1000)]));
                i2c1.set_u32("#address-cells", 1);
                i2c1.set_u32("#size-cells", 0);
                i2c1.set_str("status", "okay");

                let mut haptics = TreeNode::new("haptics@5a");
                haptics.set_str("compatible", "ti,drv2604");
                haptics.set_prop("reg", &reg(1, 0, &[(0x5a, 0)]));
                haptics.set_prop("enable-gpios", &cells(&[7, 76, 0]));
                haptics.set_u32("mode", 0x00);
                haptics.set_u32("library-sel", 0x06);
                haptics.set_u32("vib-rated-mv", 1800);
                haptics.set_u32("vib-overdrive-mv", 2000);

                i2c1.children.push(haptics);
                soc.children.push(pinctrl);
                soc.children.push(i2c1);
                tree.root.children.push(soc);
                tree
            };

            let blob = make_tree().to_blob();
            let fdt = Fdt::new(&blob).unwrap();
            assert_eq!(
                discover_from_fdt(&fdt),
                Some(DrvConfig {
                    addr: 0x5a,
                    enable_gpio: Some(GpioSpec {
                        phandle: 7,
                        pin: 76,
                        active_low: false,
                    }),
                    mode: ActuatorMode::LraClosed,
                    library_sel: 6,
                    rated_mv: 1800,
                    overdrive_mv: 2000,
                })
            );

            // Disabled haptics child is ignored.
            let mut dis_child = make_tree();
            dis_child.root.children[0].children[1].children[0].set_str("status", "disabled");
            assert_eq!(
                discover_from_fdt(&Fdt::new(&dis_child.to_blob()).unwrap()),
                None
            );

            // Disabled parent I2C controller is ignored.
            let mut dis_bus = make_tree();
            dis_bus.root.children[0].children[1].set_str("status", "disabled");
            assert_eq!(
                discover_from_fdt(&Fdt::new(&dis_bus.to_blob()).unwrap()),
                None
            );

            // Invalid mode or reg is rejected.
            let mut bad_mode = make_tree();
            bad_mode.root.children[0].children[1].children[0].set_u32("mode", 9);
            assert_eq!(
                discover_from_fdt(&Fdt::new(&bad_mode.to_blob()).unwrap()),
                None
            );

            // Empty DTB (like QEMU without Apple nodes) returns None.
            assert_eq!(
                discover_from_fdt(&Fdt::new(&Tree::default().to_blob()).unwrap()),
                None
            );
        }
    );
}
