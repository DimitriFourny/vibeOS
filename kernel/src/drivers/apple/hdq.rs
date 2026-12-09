//! Apple S5L/T7000 UART5 HDQ master and TI bq27540 battery fuel gauge (`ti,hdq-uart` +
//! `ti,bq27540-hdq`, iPhone 6 `n61`).
//!
//! Hardware wiring (from `t7000-6.dtsi` and OrchardLinux `w1-uart.c` / `bq27xxx_battery_hdq.c`):
//! - UART5 (`apple,t7000-uart` / `apple,t8010-uart` / `apple,s5l-uart`) runs at 57600 baud, 8N2.
//! - Each HDQ bit is encoded as one UART byte: `0xfe` = 1, `0xc0` = 0 (LSB first).
//! - A read transaction asserts BREAK for 250-500 us, releases for 150-500 us, transmits the 8
//!   encoded command bytes (`0x00 | reg`), ignores the 8 echoed command bytes (resynchronizing on
//!   stray break/line noise), and decodes the 8 response bytes (`>= 0xf0` -> 1, else 0).
//! - On `n61`, UART5 shares the single-wire HDQ line with the SN2400 charger behind the SN2400's
//!   HDQ mux (`REG_HDQ = 0x1d`). All bus reads take that mux through [`super::sn2400::with_hdq_ap`].

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Mutex, Once};
use crate::{dtb, info, sched, time, warn};

// Apple S5L / T8010 UART registers (OrchardLinux `include/linux/serial_s3c.h` & `samsung_tty.c`).
const ULCON: usize = 0x00;
const UCON: usize = 0x04;
const UFCON: usize = 0x08;
const UMCON: usize = 0x0c;
const UTRSTAT: usize = 0x10;
const UFSTAT: usize = 0x18;
const UTXH: usize = 0x20;
const URXH: usize = 0x24;
const UBRDIV: usize = 0x28;

const LCON_CS8: u32 = 0x3;
const LCON_STOPB: u32 = 1 << 2;
const LCON_8N2: u32 = LCON_CS8 | LCON_STOPB;

const UCON_RX_MODE_IRQ: u32 = 1 << 0;
const UCON_TX_MODE_IRQ: u32 = 1 << 2;
const UCON_SBREAK: u32 = 1 << 4;
const UCON_BASE: u32 = UCON_RX_MODE_IRQ | UCON_TX_MODE_IRQ;

const UFCON_FIFOMODE: u32 = 1 << 0;
const UFCON_RESETRX: u32 = 1 << 1;
const UFCON_RESETTX: u32 = 1 << 2;
const UFCON_RESETBOTH: u32 = UFCON_RESETRX | UFCON_RESETTX;

const UTRSTAT_TXE: u32 = 1 << 2;

const UFSTAT_RXMASK: u32 = 0x0f;
const UFSTAT_RXFULL: u32 = 1 << 8;
const UFSTAT_TXFULL: u32 = 1 << 9;

// Apple T8010/T7000 oversampling divider fields (`samsung_tty.c`).
const T8010_MAX_OSR: u32 = 16;
const T8010_MIN_OSR: u32 = 4;
const T8010_DIV_MAX: u32 = 0xffff;
const DEFAULT_CLK_HZ: u32 = 24_000_000;

// HDQ-over-UART framing (`drivers/w1/masters/w1-uart.c`).
const HDQ_BAUD: u32 = 57_600;
const HDQ_ONE: u8 = 0xfe;
const HDQ_ZERO: u8 = 0xc0;
const HDQ_RX_ONE_MIN: u8 = 0xf0;
const HDQ_CMD_READ: u8 = 0x00;
const HDQ_BREAK_US: u64 = 320;
const HDQ_RECOVERY_US: u64 = 220;
const HDQ_BYTE_TIMEOUT_NS: u64 = 60_000_000;
const HDQ_TX_TIMEOUT_NS: u64 = 10_000_000;
const HDQ_TRIES: usize = 3;
const HDQ_MAX_FAILS: u32 = 5;
const HDQ_RETRY_BACKOFF_NS: u64 = 60_000_000_000;

// TI bq27540 standard command registers (`drivers/power/supply/bq27xxx_battery.c`).
const REG_TEMP: u8 = 0x06; // 0.1 K
const REG_VOLT: u8 = 0x08; // mV
const REG_RC: u8 = 0x10; // RemainingCapacity, mAh
const REG_FCC: u8 = 0x12; // FullChargeCapacity, mAh
const REG_AI: u8 = 0x14; // AverageCurrent, signed mA
const REG_SOC: u8 = 0x2c; // StateOfCharge, 0..=100 %

/// One coherent reading from the bq27540 battery fuel gauge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GaugeSample {
    /// State of charge, 0..=100 %.
    pub soc_pct: u8,
    /// Battery terminal voltage in mV.
    pub volt_mv: u16,
    /// Average battery current in mA (positive = charging, negative = discharging).
    pub current_ma: i16,
    /// Cell temperature in tenths of a degree Celsius (e.g. `253` = `25.3 C`).
    pub temp_dc: i16,
    /// Remaining capacity in mAh.
    pub rem_mah: u16,
    /// Full-charge capacity in mAh.
    pub full_mah: u16,
}

struct HdqUart {
    regs: MmioRegion,
    ubrdiv: u32,
    uses_sn2400_mux: bool,
    lock: Mutex<()>,
    consecutive_fails: AtomicU32,
    faulted_until_ns: AtomicU64,
}

static HDQ: Once<HdqUart> = Once::new();

/// Probes the DT for an Apple UART hosting `ti,hdq-uart` -> `ti,bq27540-hdq` (or `bq27545-hdq`).
/// No-op on platforms without such a node (including QEMU).
pub fn init() {
    let fdt = dtb::get();
    let Some((uart_node, hdq_node)) = find_hdq_uart(fdt) else {
        return;
    };
    let Some((pa, len)) = uart_node.reg().next() else {
        warn!("apple-hdq: UART node has no reg");
        return;
    };
    if let Err(e) = super::pmgr::power_on(&uart_node) {
        warn!("apple-hdq: UART power-on failed: {:?}", e);
        return;
    }
    apply_pinctrl(fdt, &uart_node);
    let clk_hz = read_uart_clock_hz(fdt, &uart_node).unwrap_or(DEFAULT_CLK_HZ);
    let has_osr =
        uart_node.is_compatible("apple,t8010-uart") || uart_node.is_compatible("apple,t7000-uart");
    let ubrdiv = compute_ubrdiv(clk_hz, HDQ_BAUD, has_osr);
    let Ok(regs) = mm::ioremap(pa as usize, (len as usize).max(0x1000)) else {
        warn!("apple-hdq: ioremap {:#x} failed", pa);
        return;
    };
    let uses_sn2400_mux = hdq_node.prop("mux-states").is_some();

    let uart = HdqUart {
        regs,
        ubrdiv,
        uses_sn2400_mux,
        lock: Mutex::new(()),
        consecutive_fails: AtomicU32::new(0),
        faulted_until_ns: AtomicU64::new(0),
    };
    uart.configure_hw();
    let _ = HDQ.set(uart);
    info!(
        "apple-hdq: bq27540 on {} @ {:#x} (clk={}Hz ubrdiv={:#x} mux={})",
        uart_node.name(),
        pa,
        clk_hz,
        ubrdiv,
        uses_sn2400_mux as u8
    );
}

/// Reads a fresh battery telemetry sample from the bq27540 fuel gauge.
/// Returns `None` if no gauge is present, the link is in fault backoff, or a transfer fails.
pub fn read_sample() -> Option<GaugeSample> {
    let hdq = HDQ.get()?;
    let now = time::now_ns();
    let faulted_until = hdq.faulted_until_ns.load(Ordering::Acquire);
    if faulted_until != 0 && now < faulted_until {
        return None;
    }

    let _guard = hdq.lock.lock();
    let result = if hdq.uses_sn2400_mux {
        super::sn2400::with_hdq_ap(|| hdq.sample_unlocked()).flatten()
    } else {
        hdq.sample_unlocked()
    };

    match result {
        Some(sample) => {
            if hdq.consecutive_fails.swap(0, Ordering::AcqRel) >= HDQ_MAX_FAILS {
                info!("apple-hdq: gauge link answers again");
            }
            hdq.faulted_until_ns.store(0, Ordering::Release);
            Some(sample)
        }
        None => {
            let fails = hdq.consecutive_fails.fetch_add(1, Ordering::AcqRel) + 1;
            if fails >= HDQ_MAX_FAILS {
                if fails == HDQ_MAX_FAILS {
                    warn!(
                        "apple-hdq: {} consecutive read failures, backing off for 60 s",
                        fails
                    );
                }
                hdq.faulted_until_ns
                    .store(time::now_ns().saturating_add(HDQ_RETRY_BACKOFF_NS), Ordering::Release);
            }
            None
        }
    }
}

fn find_hdq_uart<'a>(fdt: &'a dtb::Fdt) -> Option<(dtb::Node<'a>, dtb::Node<'a>)> {
    for uart in fdt.nodes() {
        let is_s5l = uart.is_compatible("apple,t7000-uart")
            || uart.is_compatible("apple,t8010-uart")
            || uart.is_compatible("apple,s5l-uart");
        if !is_s5l {
            continue;
        }
        if let Some(st) = uart.prop_str("status")
            && st != "okay"
            && st != "ok"
        {
            continue;
        }
        for child in uart.children() {
            if !child.is_compatible("ti,hdq-uart") {
                continue;
            }
            let has_gauge = child.children().any(|g| {
                g.is_compatible("ti,bq27540-hdq")
                    || g.is_compatible("ti,bq27545-hdq")
                    || g.is_compatible("apple,j120-bq27540")
            });
            if has_gauge {
                return Some((uart, child));
            }
        }
    }
    None
}

fn apply_pinctrl(fdt: &dtb::Fdt, uart: &dtb::Node<'_>) {
    let Some(phandle) = uart.prop_u32("pinctrl-0") else {
        return;
    };
    let Some(pins) = fdt.find_phandle(phandle) else {
        return;
    };
    let Some(raw) = pins.prop("pinmux") else {
        return;
    };
    for &chunk in raw.as_chunks::<4>().0 {
        let cell = u32::from_be_bytes(chunk);
        let (pin, func) = decode_apple_pinmux(cell);
        let _ = super::pinctrl::set_function(pin, func);
    }
}

fn read_uart_clock_hz(fdt: &dtb::Fdt, uart: &dtb::Node<'_>) -> Option<u32> {
    let ph = uart.prop_u32("clocks")?;
    let clk = fdt.find_phandle(ph)?;
    clk.prop_u32("clock-frequency").filter(|&hz| hz > 0)
}

/// Decodes `APPLE_PINMUX(pin, func)` (`pin | (func << 16)`).
pub(crate) const fn decode_apple_pinmux(cell: u32) -> (u32, u32) {
    (cell & 0xffff, cell >> 16)
}

/// Computes `UBRDIV` for `baud` from `clk_hz` (matching Linux `samsung_tty.c`).
pub(crate) fn compute_ubrdiv(clk_hz: u32, baud: u32, has_osr: bool) -> u32 {
    if baud == 0 || clk_hz == 0 {
        return 0;
    }
    if !has_osr {
        let q = (clk_hz as u64 + 8 * baud as u64) / (16 * baud as u64);
        return q.saturating_sub(1).min(T8010_DIV_MAX as u64) as u32;
    }
    let mut best_err = u64::MAX;
    let mut best_osr = T8010_MAX_OSR;
    let mut best_div = 1u32;
    let mut osr = T8010_MAX_OSR;
    while osr >= T8010_MIN_OSR {
        let denom = osr as u64 * baud as u64;
        let div = (clk_hz as u64 + denom / 2) / denom;
        if div >= 1 && div <= T8010_DIV_MAX as u64 + 1 {
            let actual = clk_hz as u64 / (div * osr as u64);
            let err = actual.abs_diff(baud as u64);
            if err < best_err {
                best_err = err;
                best_osr = osr;
                best_div = div as u32;
            }
        }
        osr -= 1;
    }
    ((best_div - 1) & T8010_DIV_MAX) | ((T8010_MAX_OSR - best_osr) << 16)
}

/// Encodes one 8-bit HDQ command into 8 UART bytes (LSB first).
pub(crate) fn encode_hdq_cmd(cmd: u8) -> [u8; 8] {
    let mut out = [HDQ_ZERO; 8];
    for (bit, slot) in out.iter_mut().enumerate() {
        if cmd & (1 << bit) != 0 {
            *slot = HDQ_ONE;
        }
    }
    out
}

/// Longest tail of `(cmd[..matched], c)` that is still a prefix of `cmd`
/// (exact port of `w1_uart_hdq_echo_restart` in Linux `w1-uart.c`).
fn echo_restart(cmd: &[u8; 8], matched: usize, c: u8) -> usize {
    for len in (1..=matched).rev() {
        if cmd[len - 1] == c && cmd[..len - 1] == cmd[matched - len + 1..matched] {
            return len;
        }
    }
    usize::from(cmd[0] == c)
}

/// Pure HDQ-over-UART receiver state machine: matches the 8-byte command echo, then decodes
/// the 8-byte slave response (LSB first).
pub(crate) struct HdqDecoder {
    cmd: [u8; 8],
    rx_bit: usize,
    response: u8,
}

impl HdqDecoder {
    pub(crate) fn new(cmd: [u8; 8]) -> Self {
        Self {
            cmd,
            rx_bit: 0,
            response: 0,
        }
    }

    /// Feeds one received UART byte; returns `Some(byte)` once all 8 response symbols arrive.
    pub(crate) fn push(&mut self, c: u8) -> Option<u8> {
        if self.rx_bit < 8 {
            if c == self.cmd[self.rx_bit] {
                self.rx_bit += 1;
            } else {
                self.rx_bit = echo_restart(&self.cmd, self.rx_bit, c);
            }
            return None;
        }
        let bit = self.rx_bit - 8;
        if c >= HDQ_RX_ONE_MIN {
            self.response |= 1 << bit;
        }
        self.rx_bit += 1;
        if self.rx_bit == 16 {
            Some(self.response)
        } else {
            None
        }
    }
}

/// Converts bq27540 raw temperature (0.1 K) to tenths of a degree Celsius (`0.1 C`).
pub(crate) fn decode_temp_dc(raw_dk: u16) -> i16 {
    (raw_dk as i32 - 2731).clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

/// Validates a decoded bq27540 sample against physical sanity limits to reject wire glitches.
pub(crate) fn validate_sample(s: GaugeSample) -> Option<GaugeSample> {
    if s.soc_pct > 100 {
        return None;
    }
    if !(2000..=5000).contains(&s.volt_mv) {
        return None;
    }
    if !(-400..=1200).contains(&s.temp_dc) {
        return None;
    }
    Some(s)
}

impl HdqUart {
    fn configure_hw(&self) {
        self.regs.write32(UCON, 0);
        self.regs.write32(UMCON, 0);
        self.regs.write32(ULCON, LCON_8N2);
        self.regs.write32(UBRDIV, self.ubrdiv);
        self.regs.write32(UFCON, UFCON_FIFOMODE | UFCON_RESETBOTH);
        self.regs.write32(UFCON, UFCON_FIFOMODE);
        self.regs.write32(UCON, UCON_BASE);
    }

    fn rx_available(&self) -> bool {
        let ufstat = self.regs.read32(UFSTAT);
        (ufstat & (UFSTAT_RXMASK | UFSTAT_RXFULL)) != 0
    }

    fn drain_rx(&self) {
        for _ in 0..64 {
            if !self.rx_available() {
                break;
            }
            let _ = self.regs.read32(URXH);
        }
    }

    fn wait_tx_idle(&self) -> bool {
        let deadline = time::now_ns() + HDQ_TX_TIMEOUT_NS;
        while self.regs.read32(UTRSTAT) & UTRSTAT_TXE == 0 {
            if time::now_ns() >= deadline {
                return false;
            }
            core::hint::spin_loop();
        }
        true
    }

    /// Short sub-millisecond delay for HDQ break/recovery (220-320 us; thread context only).
    fn delay_us(us: u64) {
        let deadline = time::now_ns() + us * 1000;
        while time::now_ns() < deadline {
            core::hint::spin_loop();
        }
    }

    fn send_break(&self) -> bool {
        if !self.wait_tx_idle() {
            return false;
        }
        self.regs.write32(UCON, UCON_BASE | UCON_SBREAK);
        Self::delay_us(HDQ_BREAK_US);
        self.regs.write32(UCON, UCON_BASE);
        Self::delay_us(HDQ_RECOVERY_US);
        true
    }

    fn read_byte_once(&self, reg: u8) -> Option<u8> {
        if !self.send_break() {
            return None;
        }
        // Clear any break-induced 0x00 bytes from the RX FIFO before sending the command.
        self.regs.write32(UFCON, UFCON_FIFOMODE | UFCON_RESETRX);
        self.regs.write32(UFCON, UFCON_FIFOMODE);
        self.drain_rx();

        let cmd = encode_hdq_cmd(HDQ_CMD_READ | (reg & 0x7f));
        let mut decoder = HdqDecoder::new(cmd);

        for &b in &cmd {
            let tx_deadline = time::now_ns() + HDQ_TX_TIMEOUT_NS;
            while self.regs.read32(UFSTAT) & UFSTAT_TXFULL != 0 {
                if time::now_ns() >= tx_deadline {
                    return None;
                }
                core::hint::spin_loop();
            }
            self.regs.write32(UTXH, b as u32);
        }

        let deadline = time::now_ns() + HDQ_BYTE_TIMEOUT_NS;
        loop {
            while self.rx_available() {
                let c = (self.regs.read32(URXH) & 0xff) as u8;
                if let Some(val) = decoder.push(c) {
                    return Some(val);
                }
            }
            if time::now_ns() >= deadline {
                return None;
            }
            sched::sleep(Duration::from_millis(1));
        }
    }

    fn read_byte(&self, reg: u8) -> Option<u8> {
        for _ in 0..HDQ_TRIES {
            if let Some(v) = self.read_byte_once(reg) {
                return Some(v);
            }
        }
        None
    }

    /// Reads a 16-bit little-endian register using the bq27xxx upper/lower/upper consistency
    /// loop so a carry between bytes cannot produce a torn value.
    fn read_u16(&self, reg: u8) -> Option<u16> {
        let mut upper = self.read_byte(reg + 1)?;
        for _ in 0..3 {
            let prev = upper;
            let lower = self.read_byte(reg)?;
            upper = self.read_byte(reg + 1)?;
            if upper == prev {
                return Some(((upper as u16) << 8) | lower as u16);
            }
        }
        None
    }

    fn sample_unlocked(&self) -> Option<GaugeSample> {
        let temp_raw = self.read_u16(REG_TEMP)?;
        let volt_mv = self.read_u16(REG_VOLT)?;
        let ai_raw = self.read_u16(REG_AI)?;
        let soc_raw = self.read_u16(REG_SOC)?;
        let rem_mah = self.read_u16(REG_RC).unwrap_or(0);
        let full_mah = self.read_u16(REG_FCC).unwrap_or(0);
        let sample = GaugeSample {
            soc_pct: u8::try_from(soc_raw).ok()?,
            volt_mv,
            current_ma: ai_raw as i16,
            temp_dc: decode_temp_dc(temp_raw),
            rem_mah,
            full_mah,
        };
        validate_sample(sample)
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(fn apple_hdq_ubrdiv_and_pinmux() {
    // 24 MHz / 57600 baud with T8010 OSR: osr=16, div=26 -> (26 - 1) | ((16 - 16) << 16) = 0x19.
    assert_eq!(compute_ubrdiv(24_000_000, 57_600, true), 25);
    // 24 MHz / 1_000_000 baud: osr=12, div=2 -> (2 - 1) | ((16 - 12) << 16) = 0x40001.
    assert_eq!(compute_ubrdiv(24_000_000, 1_000_000, true), (4 << 16) | 1);
    // Legacy S5L (fixed 16x oversampling): 24 MHz / (16 * 57600) = 26 -> 25.
    assert_eq!(compute_ubrdiv(24_000_000, 57_600, false), 25);
    // APPLE_PINMUX(57, 1) == 0x10039 from t7000-n61.dtb.
    assert_eq!(decode_apple_pinmux(0x10039), (57, 1));
});

#[cfg(feature = "selftest")]
crate::ktest!(fn apple_hdq_decoder_echo_and_noise_recovery() {
    let cmd = encode_hdq_cmd(REG_VOLT); // 0x08 -> bit 3 is 1
    assert_eq!(
        cmd,
        [
            HDQ_ZERO, HDQ_ZERO, HDQ_ZERO, HDQ_ONE, HDQ_ZERO, HDQ_ZERO, HDQ_ZERO, HDQ_ZERO
        ]
    );
    let mut dec = HdqDecoder::new(cmd);
    // Stray break/glitch bytes before the echo, including a false prefix that overlaps.
    for stray in [0x00, HDQ_ZERO, HDQ_ZERO, 0x55, HDQ_ZERO] {
        assert_eq!(dec.push(stray), None);
    }
    // Full 8-byte echo.
    for &b in &cmd {
        assert_eq!(dec.push(b), None);
    }
    // Response 0xA5 (1010_0101): test threshold boundary 0xef -> 0, 0xf0 -> 1.
    let resp_syms = [0xf0, 0xef, 0xfe, 0xc0, 0x00, 0xf0, 0xef, 0xff];
    let mut out = None;
    for &s in &resp_syms {
        out = dec.push(s);
    }
    assert_eq!(out, Some(0xa5));
});

#[cfg(feature = "selftest")]
crate::ktest!(fn apple_hdq_sample_decoding_and_bounds() {
    assert_eq!(decode_temp_dc(2731), 0);
    assert_eq!(decode_temp_dc(3000), 269);
    assert_eq!(decode_temp_dc(2631), -100);

    let ok = GaugeSample {
        soc_pct: 63,
        volt_mv: 3812,
        current_ma: -142,
        temp_dc: 312,
        rem_mah: 1140,
        full_mah: 1810,
    };
    assert_eq!(validate_sample(ok), Some(ok));
    assert_eq!(validate_sample(GaugeSample { soc_pct: 101, ..ok }), None);
    assert_eq!(validate_sample(GaugeSample { volt_mv: 1500, ..ok }), None);
    assert_eq!(validate_sample(GaugeSample { temp_dc: 1500, ..ok }), None);
});
