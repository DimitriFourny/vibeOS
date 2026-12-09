//! Apple SN2400 ("Tigris") USB charger & HDQ mux on I2C1 (`apple,sn2400`, iPhone 6 `n61`).
//!
//! Covers Power Plan Phase 1 (telemetry with the `bq27540` HDQ battery gauge) and Phase 2 / P-06
//! (USB-host-coordinated input current control with VBUS-droop foldback and battery-cell thermal
//! guard, strictly following OrchardLinux `drivers/power/supply/apple_sn2400_charger.c` and
//! `drivers/mux/sn2400.c`).
//!
//! Register map:
//! - `0x07` STATUS: bit 5 VBUS present, bit 7 charging
//! - `0x09` INPUT_LIMIT: input current = 90 mA + value * 10 mA (0 when CONTROL.OFF)
//! - `0x0d` CHARGE_LIMIT: battery charge-current cap, value * 10 mA (0 = charging inhibited)
//! - `0x10` CONTROL: bits 1:0 spread spectrum, bit 2 reserved, bit 3 OFF (input path disabled)
//! - `0x11` ADC_CONTROL: channel in bits 3:1, bit 4 START (self-clearing when done)
//! - `0x12` ADC_DATA: 8-bit result
//! - `0x1d` HDQ: bit 1 FORCE_CHARGER, bit 2 REQUEST_AP, bit 5 ACK_AP
//!
//! Bootargs:
//! - `charger=ro`   read-only monitor (never writes CONTROL / INPUT_LIMIT / CHARGE_LIMIT)
//! - `charger=wall` opt-in wall-adapter VBUS-droop foldback above 500 mA (up to DT max, e.g. 2 A)

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use core::time::Duration;

use super::hdq::{self, GaugeSample};
use super::i2c;
use crate::sync::{Event, Mutex};
use crate::{bootargs, dtb, info, sched, time, warn};

const REG_STATUS: u8 = 0x07;
const STATUS_VBUS: u8 = 1 << 5;
const STATUS_CHARGING: u8 = 1 << 7;
const REG_INPUT_LIMIT: u8 = 0x09;
const REG_CHARGE_LIMIT: u8 = 0x0d;
const REG_CONTROL: u8 = 0x10;
const CONTROL_SPREAD_SPECTRUM: u8 = 0x03;
const CONTROL_RESERVED: u8 = 1 << 2;
const CONTROL_OFF: u8 = 1 << 3;
const REG_ADC_CONTROL: u8 = 0x11;
const ADC_CHANNEL_MASK: u8 = 0b1110;
const ADC_START: u8 = 1 << 4;
const REG_ADC_DATA: u8 = 0x12;

const REG_HDQ: u8 = 0x1d;
const HDQ_FORCE_CHARGER: u8 = 1 << 1;
const HDQ_REQUEST_AP: u8 = 1 << 2;
const HDQ_ACK_AP: u8 = 1 << 5;
const HDQ_MUX_POLL: Duration = Duration::from_millis(10);
const HDQ_MUX_TIMEOUT_NS: u64 = 1_000_000_000;

const INPUT_MIN_MA: u32 = 90;
const INPUT_START_MA: u32 = 300;
const INPUT_STEP_MA: u32 = 25;
const INPUT_HW_MAX_MA: u32 = 2000;
const INPUT_STEP_REG_MA: u32 = 10;
const CHARGE_STEP_MA: u32 = 10;
const DEFAULT_MAX_CHARGE_MA: u32 = 1190;
const SAFE_NOHOST_CAP_MA: u32 = 500;

const MAX_VBUS_DROOP_MV: i32 = 400;
const MIN_VBUS_MV: i32 = 4000;

const USB_SUSPEND_MA: u32 = 2;
const USB_ENUM_NS: u64 = 10_000_000_000;
const VBUS_DETACH_NS: u64 = 5_000_000_000;

const FAST_POLL: Duration = Duration::from_millis(300);
const STABLE_POLL: Duration = Duration::from_millis(2000);
const LOG_PERIOD_NS: u64 = 30_000_000_000;
const GAUGE_POLL_NS: u64 = 5_000_000_000;
const THERMAL_STALE_NS: u64 = 60_000_000_000;
const THERMAL_HYST_DC: i16 = 20; // 2.0 C
const THERMAL_REDUCED_MA: u32 = 500;

const ADC_TIMEOUT_NS: u64 = 100_000_000;
const ADC_POLL: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
enum Channel {
    Vbus = 0,
    Ibus = 2,
    VddMain = 6,
    Tjunc = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThermalLevel {
    Normal,
    Reduced,
    Off,
}

impl ThermalLevel {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Reduced => "reduced",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FoldbackState {
    Idle,
    NoLoad,
    Probe,
    Debounce,
    Settle,
}

#[derive(Clone, Copy, Debug)]
struct ThermalLimits {
    /// Hard operating limits in 0.1 C (outside -> input off).
    min_dc: i16,
    max_dc: i16,
    /// Alert limits in 0.1 C (outside -> input capped at 500 mA).
    alert_min_dc: i16,
    alert_max_dc: i16,
}

impl ThermalLimits {
    const DEFAULT: Self = Self {
        min_dc: 0,
        max_dc: 450,
        alert_min_dc: 100,
        alert_max_dc: 400,
    };

    /// Next thermal level for battery temperature `temp_dc` (0.1 C), with `2.0 C` hysteresis
    /// matching `sn2400_thermal_level()` in OrchardLinux `apple_sn2400_charger.c`.
    fn next_level(self, current: ThermalLevel, temp_dc: i16) -> ThermalLevel {
        let off_hyst = if current == ThermalLevel::Off {
            THERMAL_HYST_DC
        } else {
            0
        };
        if temp_dc <= self.min_dc + off_hyst || temp_dc >= self.max_dc - off_hyst {
            return ThermalLevel::Off;
        }
        let red_hyst = if current != ThermalLevel::Normal {
            THERMAL_HYST_DC
        } else {
            0
        };
        if temp_dc <= self.alert_min_dc + red_hyst || temp_dc >= self.alert_max_dc - red_hyst {
            return ThermalLevel::Reduced;
        }
        ThermalLevel::Normal
    }
}

#[derive(Clone, Copy)]
struct ChargerConfig {
    addr: u8,
    read_only: bool,
    allow_wall_foldback: bool,
    max_input_ma: u32,
    max_charge_ma: u32,
    thermal: ThermalLimits,
}

/// Pure policy state for foldback, USB grant arbitration, and thermal throttling.
struct PolicyState {
    foldback: FoldbackState,
    max_input_ma: u32,
    session_max_ma: u32,
    allow_wall_foldback: bool,
    target_ma: u32,
    applied_ma: u32,
    settle_cap_ma: u32,
    vbus_noload_mv: i32,
    vbus_since_ns: u64,
    vbus_absent: bool,
    vbus_absent_since_ns: u64,
    thermal_limits: ThermalLimits,
    thermal_level: ThermalLevel,
    last_temp_ns: Option<u64>,
    last_gauge_poll_ns: u64,
    last_sample: Option<GaugeSample>,
    last_log_ns: u64,
}

impl PolicyState {
    fn new(cfg: &ChargerConfig, now_ns: u64) -> Self {
        Self {
            foldback: FoldbackState::Idle,
            max_input_ma: cfg.max_input_ma,
            session_max_ma: cfg.max_input_ma,
            allow_wall_foldback: cfg.allow_wall_foldback,
            target_ma: 0,
            applied_ma: 0,
            settle_cap_ma: 0,
            vbus_noload_mv: 0,
            vbus_since_ns: now_ns,
            vbus_absent: true,
            vbus_absent_since_ns: now_ns,
            thermal_limits: cfg.thermal,
            thermal_level: ThermalLevel::Reduced, // conservative until first fresh battery temp
            last_temp_ns: None,
            last_gauge_poll_ns: 0,
            last_sample: None,
            last_log_ns: 0,
        }
    }

    /// True if a USB host is governing this VBUS session (`apple_sn2400_charger.c:415-426`).
    fn usb_host_active(&self, grant_ma: u32, configured: bool, now_ns: u64) -> bool {
        if grant_ma == 0 {
            return false;
        }
        if configured {
            return true;
        }
        if grant_ma <= USB_SUSPEND_MA {
            return false;
        }
        now_ns.saturating_sub(self.vbus_since_ns) < USB_ENUM_NS
    }

    /// Maximum input current (mA) allowed right now by host grant, wall policy, and battery temp.
    fn effective_cap_ma(&self, grant_ma: u32, configured: bool, now_ns: u64) -> u32 {
        if self.thermal_level == ThermalLevel::Off {
            return 0;
        }
        let mut cap = self.session_max_ma;
        if self.usb_host_active(grant_ma, configured, now_ns) {
            cap = cap.min(grant_ma);
        } else if !self.allow_wall_foldback {
            cap = cap.min(SAFE_NOHOST_CAP_MA);
        }
        if self.thermal_level == ThermalLevel::Reduced {
            cap = cap.min(THERMAL_REDUCED_MA);
        }
        // Any non-zero cap below SN2400's 90 mA floor (e.g. 2 mA USB suspend) disables input.
        if cap < INPUT_MIN_MA { 0 } else { cap }
    }

    fn update_thermal_sample(&mut self, sample: Option<GaugeSample>, now_ns: u64) -> bool {
        let prev = self.thermal_level;
        if let Some(s) = sample {
            self.last_sample = Some(s);
            self.last_temp_ns = Some(now_ns);
            self.thermal_level = self.thermal_limits.next_level(self.thermal_level, s.temp_dc);
        } else {
            let stale = self
                .last_temp_ns
                .is_none_or(|t| now_ns.saturating_sub(t) >= THERMAL_STALE_NS);
            if stale && self.thermal_level == ThermalLevel::Normal {
                self.thermal_level = ThermalLevel::Reduced;
            }
        }
        self.thermal_level != prev
    }

    fn vbus_drooped(&self, vbus_mv: i32) -> bool {
        self.vbus_noload_mv > vbus_mv && self.vbus_noload_mv - vbus_mv > MAX_VBUS_DROOP_MV
    }
}

/// Serializes access to the SN2400's HDQ mux (`REG_HDQ = 0x1d`) between the charger and `hdq`.
static HDQ_MUX_LOCK: Mutex<()> = Mutex::new(());
/// 7-bit I2C1 address of the SN2400 once probed (0 = absent).
static CHARGER_ADDR: AtomicU8 = AtomicU8::new(0);

/// Latest USB host current grant in mA (reported by `dwc2`, IRQ-safe).
static USB_GRANT_MA: AtomicU32 = AtomicU32::new(0);
/// Whether the USB host has set a non-zero configuration during this VBUS session.
static USB_CONFIGURED: AtomicBool = AtomicBool::new(false);
/// Wakes the charger thread immediately when the USB host changes the grant.
static WAKE_EVENT: Event = Event::new();

/// Called by `dwc2` (including from IRQ context) whenever the USB host changes the device's
/// power budget: `SET_CONFIGURATION(1)` -> `(500, true)`, `USBRST` / unconfigured -> `(100, false)`,
/// `USBSUSP` -> `(2, configured)`, `WKUP` -> `(if configured { 500 } else { 100 }, configured)`.
pub fn set_usb_grant(ma: u32, configured: bool) {
    USB_CONFIGURED.store(configured, Ordering::Release);
    let prev = USB_GRANT_MA.swap(ma, Ordering::AcqRel);
    if prev != ma {
        WAKE_EVENT.set();
    }
}

/// Routes the SN2400 HDQ mux to the application processor (`UART5`), runs `f`, and returns the
/// mux to the charger (`ROUTE_CHARGER`, idle state). Returns `None` if SN2400 is absent or the
/// mux handshake times out.
pub fn with_hdq_ap<T>(f: impl FnOnce() -> T) -> Option<T> {
    let addr = CHARGER_ADDR.load(Ordering::Acquire);
    if addr == 0 {
        return None;
    }
    let _guard = HDQ_MUX_LOCK.lock();
    if !hdq_request_ap(addr) {
        return None;
    }
    let out = f();
    let _ = hdq_route_charger(addr);
    Some(out)
}

pub fn init() {
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("apple,sn2400").next() else {
        return;
    };
    let Some(addr) = node.prop_u32("reg").and_then(|a| u8::try_from(a).ok()) else {
        warn!("apple-sn2400: node has no I2C address");
        return;
    };
    let Some(status) = i2c::read_reg8_i2c1(addr, REG_STATUS) else {
        warn!("apple-sn2400: no answer at I2C1 {:#04x}", addr);
        return;
    };
    CHARGER_ADDR.store(addr, Ordering::Release);

    let cfg = parse_config(fdt, &node, addr);
    info!(
        "apple-sn2400: charger at I2C1 {:#04x} (status {:#04x} mode={} max_in={}mA max_chg={}mA bat={}..{}C)",
        addr,
        status,
        if cfg.read_only {
            "ro"
        } else if cfg.allow_wall_foldback {
            "wall"
        } else {
            "usb"
        },
        cfg.max_input_ma,
        cfg.max_charge_ma,
        cfg.thermal.min_dc / 10,
        cfg.thermal.max_dc / 10
    );

    if !cfg.read_only {
        restore_charge_limit_if_needed(addr, cfg.max_charge_ma);
    }

    let _ = sched::spawn("apple-sn2400", move || charger_thread(cfg));
}

fn parse_config(fdt: &dtb::Fdt, sn2400_node: &dtb::Node<'_>, addr: u8) -> ChargerConfig {
    let child = sn2400_node
        .children()
        .find(|c| c.is_compatible("apple,sn2400-charger"));
    let dt_ro = child
        .as_ref()
        .is_some_and(|c| c.prop("apple,read-only").is_some());
    let arg = bootargs::value("charger");
    let read_only = match arg {
        Some("ro") | Some("off") => true,
        Some("on") | Some("usb") | Some("wall") => false,
        _ => dt_ro,
    };
    let allow_wall_foldback = matches!(arg, Some("wall"));

    let max_input_ma = child
        .as_ref()
        .and_then(|c| c.prop_u32("input-current-limit-microamp"))
        .map(|ua| (ua / 1000).clamp(INPUT_START_MA, INPUT_HW_MAX_MA))
        .unwrap_or(INPUT_HW_MAX_MA);
    let max_input_ma = decode_input_limit(encode_input_limit(max_input_ma));

    let bat_node = child
        .as_ref()
        .and_then(|c| c.prop_u32("monitored-battery"))
        .and_then(|ph| fdt.find_phandle(ph))
        .or_else(|| fdt.find_compatible("simple-battery").next());

    let max_charge_ma = bat_node
        .as_ref()
        .and_then(|b| b.prop_u32("constant-charge-current-max-microamp"))
        .map(|ua| {
            let ma = (ua / 1000).clamp(100, u8::MAX as u32 * CHARGE_STEP_MA);
            ma - (ma % CHARGE_STEP_MA)
        })
        .unwrap_or(DEFAULT_MAX_CHARGE_MA);

    let mut thermal = ThermalLimits::DEFAULT;
    if let Some(b) = bat_node {
        if let Some((min_c, max_c)) = read_be32_pair(&b, "operating-range-celsius") {
            thermal.min_dc = min_c.saturating_mul(10).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            thermal.max_dc = max_c.saturating_mul(10).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
        if let Some((amin_c, amax_c)) = read_be32_pair(&b, "alert-celsius") {
            thermal.alert_min_dc = amin_c
                .saturating_mul(10)
                .clamp(i16::MIN as i32, i16::MAX as i32)
                as i16;
            thermal.alert_max_dc = amax_c
                .saturating_mul(10)
                .clamp(i16::MIN as i32, i16::MAX as i32)
                as i16;
        }
    }

    ChargerConfig {
        addr,
        read_only,
        allow_wall_foldback,
        max_input_ma,
        max_charge_ma,
        thermal,
    }
}

fn read_be32_pair(node: &dtb::Node<'_>, prop: &str) -> Option<(i32, i32)> {
    let raw = node.prop(prop)?;
    if raw.len() < 8 {
        return None;
    }
    let a = i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let b = i32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    Some((a, b))
}

fn restore_charge_limit_if_needed(addr: u8, max_charge_ma: u32) {
    let Some(cur) = i2c::read_reg8_i2c1(addr, REG_CHARGE_LIMIT) else {
        return;
    };
    let max_reg = (max_charge_ma / CHARGE_STEP_MA).min(u8::MAX as u32) as u8;
    if cur == 0 {
        warn!(
            "apple-sn2400: charge limit was 0 (inhibited), restoring {}mA",
            max_reg as u32 * CHARGE_STEP_MA
        );
        let _ = i2c::write_reg8_i2c1(addr, REG_CHARGE_LIMIT, max_reg);
    } else if cur > max_reg {
        let _ = i2c::write_reg8_i2c1(addr, REG_CHARGE_LIMIT, max_reg);
    }
}

fn charger_thread(cfg: ChargerConfig) {
    if cfg.read_only {
        loop {
            let gauge = hdq::read_sample();
            log_sample(cfg.addr, gauge, ThermalLevel::Normal, USB_GRANT_MA.load(Ordering::Acquire));
            sched::sleep(Duration::from_secs(30));
        }
    }

    let mut st = PolicyState::new(&cfg, time::now_ns());
    loop {
        WAKE_EVENT.reset();
        let next_wait = step_control(&cfg, &mut st);
        let _ = WAKE_EVENT.wait_timeout(next_wait);
    }
}

fn step_control(cfg: &ChargerConfig, st: &mut PolicyState) -> Duration {
    let now = time::now_ns();
    let Some(status) = i2c::read_reg8_i2c1(cfg.addr, REG_STATUS) else {
        fail_safe(cfg.addr, st, "status read failed");
        return STABLE_POLL;
    };

    let vbus = status & STATUS_VBUS != 0;
    if !vbus {
        if st.applied_ma != 0 {
            let _ = set_input_limit(cfg.addr, 0);
            st.applied_ma = 0;
        }
        st.foldback = FoldbackState::Idle;
        st.target_ma = 0;
        st.settle_cap_ma = 0;
        USB_CONFIGURED.store(false, Ordering::Release);
        if !st.vbus_absent {
            st.vbus_absent = true;
            st.vbus_absent_since_ns = now;
        } else if now.saturating_sub(st.vbus_absent_since_ns) >= VBUS_DETACH_NS {
            st.session_max_ma = st.max_input_ma;
        }
        maybe_poll_gauge_and_log(cfg, st, now, false);
        return STABLE_POLL;
    }

    if st.vbus_absent {
        if now.saturating_sub(st.vbus_absent_since_ns) >= VBUS_DETACH_NS {
            st.session_max_ma = st.max_input_ma;
        }
        st.vbus_since_ns = now;
        st.vbus_absent = false;
    }

    // Refresh battery temperature from bq27540 every GAUGE_POLL_NS.
    let mut log_now = false;
    if st.last_gauge_poll_ns == 0 || now.saturating_sub(st.last_gauge_poll_ns) >= GAUGE_POLL_NS {
        st.last_gauge_poll_ns = now;
        let sample = hdq::read_sample();
        if st.update_thermal_sample(sample, now) {
            warn!(
                "apple-sn2400: battery thermal level -> {}",
                st.thermal_level.as_str()
            );
            log_now = true;
        }
    }

    let grant_ma = USB_GRANT_MA.load(Ordering::Acquire);
    let configured = USB_CONFIGURED.load(Ordering::Acquire);
    let cap_ma = st.effective_cap_ma(grant_ma, configured, now);

    if cap_ma == 0 {
        if st.applied_ma != 0 {
            let _ = set_input_limit(cfg.addr, 0);
            st.applied_ma = 0;
            log_now = true;
        }
        st.foldback = FoldbackState::Idle;
        st.target_ma = 0;
        st.settle_cap_ma = 0;
        maybe_log(cfg, st, now, grant_ma, log_now);
        return STABLE_POLL;
    }

    // Host or thermal guard lowered the cap below our active target: drop immediately.
    if !matches!(st.foldback, FoldbackState::Idle | FoldbackState::NoLoad)
        && st.target_ma > cap_ma
    {
        match set_input_limit(cfg.addr, cap_ma) {
            Some(applied) => {
                st.applied_ma = applied;
                st.target_ma = cap_ma;
                st.settle_cap_ma = 0;
                st.foldback = FoldbackState::Probe;
                maybe_log(cfg, st, now, grant_ma, true);
                return FAST_POLL;
            }
            None => {
                fail_safe(cfg.addr, st, "lower cap write failed");
                return STABLE_POLL;
            }
        }
    }

    let mut next_poll = STABLE_POLL;
    match st.foldback {
        FoldbackState::Idle => {
            if set_input_limit(cfg.addr, 0).is_none() {
                fail_safe(cfg.addr, st, "noload disable failed");
                return STABLE_POLL;
            }
            st.applied_ma = 0;
            st.foldback = FoldbackState::NoLoad;
            next_poll = FAST_POLL;
        }
        FoldbackState::NoLoad => {
            let Some(vbus_mv) = read_vbus_valid(cfg.addr) else {
                fail_safe(cfg.addr, st, "vbus noload out of range");
                return STABLE_POLL;
            };
            st.vbus_noload_mv = vbus_mv;
            st.target_ma = cap_ma.min(INPUT_START_MA);
            let Some(applied) = set_input_limit(cfg.addr, st.target_ma) else {
                fail_safe(cfg.addr, st, "start input limit write failed");
                return STABLE_POLL;
            };
            st.applied_ma = applied;
            st.foldback = FoldbackState::Probe;
            next_poll = FAST_POLL;
        }
        FoldbackState::Probe => {
            let Some(vbus_mv) = read_vbus_valid(cfg.addr) else {
                fail_safe(cfg.addr, st, "vbus probe out of range");
                return STABLE_POLL;
            };
            if st.vbus_drooped(vbus_mv) {
                st.foldback = FoldbackState::Debounce;
            } else if st.applied_ma >= cap_ma {
                st.settle_cap_ma = cap_ma;
                st.foldback = FoldbackState::Settle;
                log_now = true;
            } else {
                let req = (st.target_ma + INPUT_STEP_MA).min(cap_ma);
                let Some(applied) = set_input_limit(cfg.addr, req) else {
                    fail_safe(cfg.addr, st, "raise input limit failed");
                    return STABLE_POLL;
                };
                st.target_ma = req;
                st.applied_ma = applied;
            }
            next_poll = FAST_POLL;
        }
        FoldbackState::Debounce => {
            let Some(vbus_mv) = read_vbus_valid(cfg.addr) else {
                fail_safe(cfg.addr, st, "vbus debounce out of range");
                return STABLE_POLL;
            };
            if st.vbus_drooped(vbus_mv) {
                let req = step_down_ma(st.target_ma);
                let Some(applied) = set_input_limit(cfg.addr, req) else {
                    fail_safe(cfg.addr, st, "lower input limit failed");
                    return STABLE_POLL;
                };
                st.target_ma = req;
                st.applied_ma = applied;
                st.settle_cap_ma = 0;
                st.foldback = if applied != 0 {
                    FoldbackState::Settle
                } else {
                    FoldbackState::NoLoad
                };
                log_now = true;
            } else {
                st.foldback = FoldbackState::Probe;
            }
            next_poll = FAST_POLL;
        }
        FoldbackState::Settle => {
            let Some(vbus_mv) = read_vbus_valid(cfg.addr) else {
                fail_safe(cfg.addr, st, "vbus settle out of range");
                return STABLE_POLL;
            };
            if st.vbus_drooped(vbus_mv) {
                let req = step_down_ma(st.target_ma);
                let Some(applied) = set_input_limit(cfg.addr, req) else {
                    fail_safe(cfg.addr, st, "settle foldback failed");
                    return STABLE_POLL;
                };
                st.target_ma = req;
                st.applied_ma = applied;
                st.settle_cap_ma = 0;
                if applied == 0 {
                    st.foldback = FoldbackState::NoLoad;
                }
                log_now = true;
            } else if st.settle_cap_ma != 0 {
                if cap_ma > st.settle_cap_ma {
                    st.foldback = FoldbackState::Probe;
                    next_poll = FAST_POLL;
                }
            } else if st.target_ma != 0 {
                st.session_max_ma = st.session_max_ma.min(st.target_ma);
            }
        }
    }

    maybe_log(cfg, st, now, grant_ma, log_now);
    next_poll
}

fn maybe_poll_gauge_and_log(cfg: &ChargerConfig, st: &mut PolicyState, now: u64, force: bool) {
    if st.last_log_ns == 0 || force || now.saturating_sub(st.last_log_ns) >= LOG_PERIOD_NS {
        let sample = hdq::read_sample();
        st.update_thermal_sample(sample, now);
        st.last_log_ns = now;
        log_sample(
            cfg.addr,
            st.last_sample,
            st.thermal_level,
            USB_GRANT_MA.load(Ordering::Acquire),
        );
    }
}

fn maybe_log(cfg: &ChargerConfig, st: &mut PolicyState, now: u64, grant_ma: u32, force: bool) {
    if st.last_log_ns == 0 || force || now.saturating_sub(st.last_log_ns) >= LOG_PERIOD_NS {
        st.last_log_ns = now;
        log_sample(cfg.addr, st.last_sample, st.thermal_level, grant_ma);
    }
}

fn fail_safe(addr: u8, st: &mut PolicyState, reason: &str) {
    warn!("apple-sn2400: {} — disabling USB input", reason);
    let _ = set_input_limit(addr, 0);
    st.foldback = FoldbackState::Idle;
    st.target_ma = 0;
    st.applied_ma = 0;
    st.settle_cap_ma = 0;
}

/// Requests the SN2400 HDQ mux for the AP (`drivers/mux/sn2400.c:sn2400_hdq_request_ap`).
fn hdq_request_ap(addr: u8) -> bool {
    if !i2c::write_reg8_i2c1(addr, REG_HDQ, HDQ_REQUEST_AP) {
        return false;
    }
    let deadline = time::now_ns() + HDQ_MUX_TIMEOUT_NS;
    loop {
        if let Some(v) = i2c::read_reg8_i2c1(addr, REG_HDQ)
            && v & HDQ_ACK_AP != 0
        {
            return true;
        }
        if time::now_ns() >= deadline {
            return false;
        }
        sched::sleep(HDQ_MUX_POLL);
    }
}

/// Returns the SN2400 HDQ mux to the charger (`drivers/mux/sn2400.c:sn2400_hdq_set`).
fn hdq_route_charger(addr: u8) -> bool {
    let Some(status) = i2c::read_reg8_i2c1(addr, REG_STATUS) else {
        return false;
    };
    if status & STATUS_CHARGING != 0 {
        return i2c::write_reg8_i2c1(addr, REG_HDQ, 0);
    }
    if !hdq_request_ap(addr) {
        return false;
    }
    i2c::write_reg8_i2c1(addr, REG_HDQ, HDQ_REQUEST_AP | HDQ_FORCE_CHARGER)
}

fn encode_input_limit(ma: u32) -> u8 {
    let clamped = ma.clamp(INPUT_MIN_MA, INPUT_HW_MAX_MA);
    ((clamped - INPUT_MIN_MA) / INPUT_STEP_REG_MA).min(u8::MAX as u32) as u8
}

fn decode_input_limit(reg: u8) -> u32 {
    INPUT_MIN_MA + reg as u32 * INPUT_STEP_REG_MA
}

fn step_down_ma(current_ma: u32) -> u32 {
    if current_ma <= INPUT_MIN_MA {
        0
    } else {
        current_ma.saturating_sub(INPUT_STEP_MA).max(INPUT_MIN_MA)
    }
}

/// Programs SN2400 input path and current limit (`apple_sn2400_charger.c:287-357`).
/// Returns the quantized current limit in mA applied to the hardware.
fn set_input_limit(addr: u8, req_ma: u32) -> Option<u32> {
    if req_ma < INPUT_MIN_MA {
        if !i2c::write_reg8_i2c1(addr, REG_CONTROL, CONTROL_RESERVED | CONTROL_OFF) {
            return None;
        }
        if !i2c::write_reg8_i2c1(addr, REG_INPUT_LIMIT, 0) {
            return None;
        }
        return Some(0);
    }

    let reg = encode_input_limit(req_ma);
    let applied_ma = decode_input_limit(reg);

    // Give the charger the HDQ bus before enabling its input path; CONTROL must precede INPUT_LIMIT.
    let _mux = HDQ_MUX_LOCK.lock();
    if !hdq_route_charger(addr) {
        return None;
    }
    let ctl = CONTROL_SPREAD_SPECTRUM | CONTROL_RESERVED;
    if !i2c::write_reg8_i2c1(addr, REG_CONTROL, ctl)
        || !i2c::write_reg8_i2c1(addr, REG_INPUT_LIMIT, reg)
    {
        let _ = i2c::write_reg8_i2c1(addr, REG_CONTROL, CONTROL_RESERVED | CONTROL_OFF);
        return None;
    }
    Some(applied_ma)
}

fn read_vbus_valid(addr: u8) -> Option<i32> {
    let mv = adc(addr, Channel::Vbus)?;
    (mv >= MIN_VBUS_MV).then_some(mv)
}

/// Runs one conversion and returns the raw 8-bit result.
fn adc_raw(addr: u8, ch: Channel) -> Option<u8> {
    if !i2c::write_reg8_i2c1(
        addr,
        REG_ADC_CONTROL,
        (ch as u8 & ADC_CHANNEL_MASK) | ADC_START,
    ) {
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

/// Converts a raw ADC result to mV, mA or milli-degrees C (scales from iOS).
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
        decode_input_limit(input_reg)
    }
}

fn log_sample(addr: u8, gauge: Option<GaugeSample>, therm: ThermalLevel, grant_ma: u32) {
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
    let ibus_ma = if vbus {
        opt(adc(addr, Channel::Ibus))
    } else {
        0
    };
    let vsys_mv = opt(adc(addr, Channel::VddMain));
    let tj_c = adc(addr, Channel::Tjunc).map_or(-1, |m| m / 1000);
    let t_s = time::now_ns() / 1_000_000_000;
    let ilim = input_limit_ma(control, input);
    let chglim = charge as u32 * CHARGE_STEP_MA;
    let chg = (status & STATUS_CHARGING != 0) as u8;

    if let Some(g) = gauge {
        let sign = if g.temp_dc < 0 { "-" } else { "" };
        let abs_t = g.temp_dc.unsigned_abs();
        info!(
            "power: t={}s bat={}% {}mV {}mA {}{}.{}C ({}/{}mAh) vbus={} {}mV ibus={}mA vsys={}mV tj={}C ilim={}mA chglim={}mA grant={}mA therm={} charging={} ctl={:#04x}",
            t_s,
            g.soc_pct,
            g.volt_mv,
            g.current_ma,
            sign,
            abs_t / 10,
            abs_t % 10,
            g.rem_mah,
            g.full_mah,
            vbus as u8,
            vbus_mv,
            ibus_ma,
            vsys_mv,
            tj_c,
            ilim,
            chglim,
            grant_ma,
            therm.as_str(),
            chg,
            control
        );
    } else {
        info!(
            "power: t={}s bat=n/a vbus={} {}mV ibus={}mA vsys={}mV tj={}C ilim={}mA chglim={}mA grant={}mA therm={} charging={} ctl={:#04x}",
            t_s,
            vbus as u8,
            vbus_mv,
            ibus_ma,
            vsys_mv,
            tj_c,
            ilim,
            chglim,
            grant_ma,
            therm.as_str(),
            chg,
            control
        );
    }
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
    assert_eq!(encode_input_limit(500), 41);
    assert_eq!(decode_input_limit(encode_input_limit(2000)), 2000);
    assert_eq!(encode_input_limit(90), 0);
    assert_eq!(encode_input_limit(9999), 191);
});

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_status_and_limits_decode() {
    assert_eq!(STATUS_VBUS, 0x20);
    assert_eq!(STATUS_CHARGING, 0x80);
    let status = STATUS_VBUS | STATUS_CHARGING;
    assert!(status & STATUS_VBUS != 0 && status & STATUS_CHARGING != 0);
    const { assert!(STATUS_VBUS & STATUS_CHARGING == 0) };
    assert_eq!(150u32 * CHARGE_STEP_MA, 1500);
    assert_eq!(input_limit_ma(0, 255), 90 + 2550);
    assert_eq!(input_limit_ma(!CONTROL_OFF, 41), 500);
    assert_eq!(CONTROL_OFF, 0x08);
    for ch in [
        Channel::Vbus,
        Channel::Ibus,
        Channel::VddMain,
        Channel::Tjunc,
    ] {
        assert_eq!(ch as u8 & ADC_CHANNEL_MASK, ch as u8);
        assert_eq!(ch as u8 & ADC_START, 0);
    }
    assert_eq!(adc_scale(Channel::Vbus, 0), 0);
    assert_eq!(adc_scale(Channel::VddMain, 0), 2500);
});

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_thermal_hysteresis_and_stale() {
    let lim = ThermalLimits::DEFAULT; // 0..45 C hard, 10..40 C alert, 2 C hyst
    // Normal range: 25.0 C -> Normal.
    assert_eq!(lim.next_level(ThermalLevel::Normal, 250), ThermalLevel::Normal);
    // Crosses alert ceiling at 40.0 C -> Reduced.
    assert_eq!(lim.next_level(ThermalLevel::Normal, 400), ThermalLevel::Reduced);
    // Stays Reduced at 38.5 C until below 38.0 C (40.0 - 2.0 hyst).
    assert_eq!(lim.next_level(ThermalLevel::Reduced, 385), ThermalLevel::Reduced);
    assert_eq!(lim.next_level(ThermalLevel::Reduced, 379), ThermalLevel::Normal);
    // Crosses hard ceiling at 45.0 C -> Off.
    assert_eq!(lim.next_level(ThermalLevel::Reduced, 450), ThermalLevel::Off);
    // Stays Off at 43.5 C until below 43.0 C (45.0 - 2.0 hyst).
    assert_eq!(lim.next_level(ThermalLevel::Off, 435), ThermalLevel::Off);
    assert_eq!(lim.next_level(ThermalLevel::Off, 429), ThermalLevel::Reduced);
    // Cold side: 0.0 C -> Off, recovers at > 2.0 C -> Reduced, > 12.0 C -> Normal.
    assert_eq!(lim.next_level(ThermalLevel::Normal, 0), ThermalLevel::Off);
    assert_eq!(lim.next_level(ThermalLevel::Off, 19), ThermalLevel::Off);
    assert_eq!(lim.next_level(ThermalLevel::Off, 21), ThermalLevel::Reduced);
    assert_eq!(lim.next_level(ThermalLevel::Reduced, 121), ThermalLevel::Normal);
});

#[cfg(feature = "selftest")]
crate::ktest!(fn sn2400_policy_usb_grant_wall_and_droop() {
    let cfg = ChargerConfig {
        addr: 0x75,
        read_only: false,
        allow_wall_foldback: false,
        max_input_ma: 2000,
        max_charge_ma: 1190,
        thermal: ThermalLimits::DEFAULT,
    };
    let mut st = PolicyState::new(&cfg, 1_000_000_000);
    st.vbus_absent = false;
    st.vbus_since_ns = 1_000_000_000;

    // Fresh 25 C battery temperature upgrades thermal level to Normal.
    let ok_bat = GaugeSample {
        soc_pct: 50,
        volt_mv: 3850,
        current_ma: 100,
        temp_dc: 250,
        rem_mah: 900,
        full_mah: 1800,
    };
    assert!(st.update_thermal_sample(Some(ok_bat), 2_000_000_000));
    assert_eq!(st.thermal_level, ThermalLevel::Normal);

    // Unconfigured USB host within 10 s enum window: capped at 100 mA.
    assert_eq!(st.effective_cap_ma(100, false, 3_000_000_000), 100);
    // Configured USB host (500 mA): capped at 500 mA.
    assert_eq!(st.effective_cap_ma(500, true, 3_000_000_000), 500);
    // Configured USB host suspended (2 mA < 90 mA floor): input disabled (0 mA).
    assert_eq!(st.effective_cap_ma(2, true, 3_000_000_000), 0);
    // No host after enum window: safe default caps at 500 mA without `charger=wall`.
    assert_eq!(st.effective_cap_ma(2, false, 20_000_000_000), 500);
    // With `charger=wall` and Normal temp: allows up to 2000 mA.
    st.allow_wall_foldback = true;
    assert_eq!(st.effective_cap_ma(2, false, 20_000_000_000), 2000);
    // Missing gauge temp for > 60 s degrades Normal -> Reduced (500 mA cap).
    assert!(st.update_thermal_sample(None, 70_000_000_000));
    assert_eq!(st.thermal_level, ThermalLevel::Reduced);
    assert_eq!(st.effective_cap_ma(2, false, 70_000_000_000), 500);
    // Over-temp (46 C) cuts input off completely (0 mA).
    assert!(st.update_thermal_sample(
        Some(GaugeSample { temp_dc: 460, ..ok_bat }),
        71_000_000_000
    ));
    assert_eq!(st.effective_cap_ma(500, true, 71_000_000_000), 0);

    // VBUS droop check: > 400 mV below no-load triggers foldback.
    st.vbus_noload_mv = 5050;
    assert!(!st.vbus_drooped(4650));
    assert!(st.vbus_drooped(4649));
    assert_eq!(step_down_ma(300), 275);
    assert_eq!(step_down_ma(100), 90);
    assert_eq!(step_down_ma(90), 0);
});
