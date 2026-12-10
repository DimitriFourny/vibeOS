//! Apple Z2 Gen1 capacitive touchscreen driver (`apple,n61-touchscreen`).
//!
//! Hardware sequence for iPhone 6 (`n61`, Apple A8 T7000):
//! 1. Enable Chestnut analog HV rail (`I2C0 0x27` reg `0x05` bit 4) + 1 ms settle
//! 2. Enable D2186 PMIC touch core rail (`I2C0 0x74` reg `0x0085` bit 1)
//! 3. Enable the PMGR touch clock (`apple,t7000-touch-clock` from `clocks`, 32.768 kHz)
//! 4. Release active-low reset (`GPIO2`), verify ROM readiness over SPI2
//! 5. Upload `Z2FW` v1 firmware (`/lib/firmware/apple/n61-fwstart.z2fw` from initrd)
//!    including unit calibration packets built from `apple,z2-cal-blob` and
//!    `apple,z2-prox-cal-blob` forwarded by `m1n1` in the live DTB
//! 6. Drain Gen1 2-phase `0xeb` touch reports whenever `GPIO3` (active-low) asserts,
//!    publishing scaled `EV_ABS` (`ABS_X`/`ABS_Y`) + `BTN_LEFT` events into `drivers::input`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use super::{i2c, pinctrl, spi};
use crate::drivers::input::{self, AbsInfo, DeviceKind, InputDeviceInfo, InputEvent, ev};
use crate::sync::{Event, Once};
use crate::{dtb, fs, info, mm, sched, time, warn};

const Z2FW_MAGIC: &[u8; 4] = b"Z2FW";
const CHUNK_RAW: u32 = 0;
const CHUNK_BLOB_ACK: u32 = 1;
const CHUNK_CALIBRATION: u32 = 6;

const ACK_BYTES: [u8; 2] = [0x1a, 0xa1];

const CMD_READ_INT_DATA: u8 = 0xeb;
const REPLY_INT_DATA: u8 = 0xe1;

/// Fallbacks for a device tree without `interrupts-extended` / `reset-gpios`.
struct TouchProfile {
    compatible: &'static str,
    firmware: &'static str,
    width: u32,
    height: u32,
    irq_gpio: u32,
    reset_gpio: u32,
}

const TOUCH_PROFILES: &[TouchProfile] = &[TouchProfile {
    compatible: "apple,n61-touchscreen",
    firmware: "apple/n61-fwstart.z2fw",
    width: 750,
    height: 1334,
    irq_gpio: 3,
    reset_gpio: 2,
}];

struct TouchState {
    dev_id: u8,
    width: u32,
    height: u32,
    sensor_min_x: i32,
    sensor_max_x: i32,
    sensor_min_y: i32,
    sensor_max_y: i32,
    irq_gpio: u32,
    /// The touch line raises a pinctrl interrupt (else the thread polls the level).
    irq: bool,
}

static TOUCH: Once<TouchState> = Once::new();
static TOUCH_EVENT: Event = Event::new();
/// Safety net for the interrupt-driven wait: a lost edge costs at most this much latency.
const IRQ_RECHECK: Duration = Duration::from_secs(2);

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Builds an HBPP Gen1 calibration blob packet (`18 e1 30 01 ...`).
fn build_cal_packet(addr: u32, cal: &[u8]) -> Vec<u8> {
    let padded_len = (cal.len() + 3) & !3;
    let words = (padded_len / 4) as u16;
    let mut pkt = Vec::with_capacity(12 + padded_len + 4);
    pkt.extend_from_slice(&[0x18, 0xe1, 0x30, 0x01]);
    pkt.extend_from_slice(&words.to_be_bytes());
    pkt.extend_from_slice(&((addr & 0xffff) as u16).to_be_bytes());
    pkt.extend_from_slice(&((addr >> 16) as u16).to_be_bytes());
    // Header checksum: sum of the 6 len/addr bytes (BE16)
    let hdr_sum: u16 = pkt[4..10].iter().map(|&b| b as u16).sum();
    pkt.extend_from_slice(&hdr_sum.to_be_bytes());

    // Data: zero-padded to 4 bytes, 16-bit byte-swapped
    let mut data_sum: u32 = 0;
    for &b in cal {
        data_sum = data_sum.wrapping_add(b as u32);
    }
    let mut i = 0;
    while i < padded_len {
        let b0 = cal.get(i).copied().unwrap_or(0);
        let b1 = cal.get(i + 1).copied().unwrap_or(0);
        pkt.push(b1);
        pkt.push(b0);
        i += 2;
    }
    pkt.extend_from_slice(&((data_sum & 0xffff) as u16).to_be_bytes());
    pkt.extend_from_slice(&((data_sum >> 16) as u16).to_be_bytes());
    pkt
}

/// Sends a Z2 blob in a single CS-low transaction followed by `1a a1` ACK.
/// Keeping CS asserted across the whole HBPP blob is required by N61 Z2 ROM.
fn send_blob_ack(data: &[u8]) -> bool {
    let mut rx = vec![0u8; data.len().max(2)];
    if !spi::transfer(data, &mut rx[..data.len()]) {
        return false;
    }
    sched::sleep(Duration::from_millis(1));
    let mut ack_rx = [0u8; 2];
    if !spi::transfer(&ACK_BYTES, &mut ack_rx) {
        return false;
    }
    sched::sleep(Duration::from_millis(2));
    true
}

const GEN1_PREAMBLE: [u8; 2] = [0x19, 0xc1];
const GEN1_CHECK: [u8; 16] = [
    0x1a, 0xa1, 0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1,
    0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1,
];

fn is_rom_word_valid(w: u16) -> bool {
    matches!(w, 0x18e1 | 0x1aa1 | 0x1f01 | 0x4879 | 0x4969 | 0x4ad1 | 0x4bc1)
}

fn wait_rom_ready() -> bool {
    let mut rx = [0u8; 16];
    for _ in 0..50 {
        if spi::transfer(&GEN1_CHECK, &mut rx) {
            let w0 = u16::from_be_bytes([rx[0], rx[1]]);
            let w1 = u16::from_be_bytes([rx[2], rx[3]]);
            if is_rom_word_valid(w0) && is_rom_word_valid(w1) {
                info!("apple-z2: ROM ready ({:#06x} {:#06x})", w0, w1);
                return true;
            }
        }
        sched::sleep(Duration::from_millis(5));
    }
    warn!(
        "apple-z2: ROM readiness check timed out (last rx={:02x} {:02x} {:02x} {:02x})",
        rx[0], rx[1], rx[2], rx[3]
    );
    false
}

fn enable_power_and_clock(reset_gpio: u32, clk_pa: Option<u64>) {
    // Hold reset LOW (asserted) while powering rails and clock (`apple_z2_n61_power_on`).
    pinctrl::set_output(reset_gpio, false);

    i2c::log_state();
    // 1. Chestnut touch HV analog supply (I2C0 0x27 reg 0x05 bit 4), preserve bits 0..2.
    match i2c::read_reg8(0x27, 0x05) {
        Some(v) => {
            let _ = i2c::write_reg8(0x27, 0x05, v | (1 << 4));
            sched::sleep(Duration::from_millis(2));
        }
        None => warn!("apple-z2: touch HV supply (i2c 0x27) not reachable"),
    }
    // 2. D2186 PMIC touch core supply (I2C0 0x74 reg 0x0085 bit 1)
    match i2c::read_reg16(0x74, 0x0085) {
        Some(v) => {
            let _ = i2c::write_reg16(0x74, 0x0085, v | (1 << 1));
        }
        None => warn!("apple-z2: touch core supply (i2c 0x74) not reachable"),
    }
    sched::sleep(Duration::from_millis(5));

    // 3. PMGR T7000 touch 32.768 kHz clock:
    //    BIT(31) = DISABLE (must clear!), BIT(19) = ENABLE, BIT(18) = BUSY, bits 9:0 = divider.
    //    24 MHz / 32768 Hz = 732.
    let Some(clk_pa) = clk_pa else {
        warn!("apple-z2: no touch clock in the device tree");
        return;
    };
    if let Ok(clk) = mm::ioremap(clk_pa as usize, 0x1000) {
        const CLK_DISABLE: u32 = 1 << 31;
        const CLK_ENABLE: u32 = 1 << 19;
        const CLK_BUSY: u32 = 1 << 18;
        const CLK_DIV_MASK: u32 = 0x3ff;
        const CLK_DIV_32768: u32 = 732;

        let mut v = clk.read32(0) & !CLK_DISABLE;
        clk.write32(0, v);
        sched::sleep(Duration::from_micros(50));
        v = (v & !CLK_DIV_MASK) | CLK_ENABLE | CLK_DIV_32768;
        clk.write32(0, v);
        let deadline = time::now_ns() + 50_000_000;
        while (clk.read32(0) & CLK_BUSY) != 0 && time::now_ns() < deadline {
            core::hint::spin_loop();
        }
    } else {
        warn!("apple-z2: touch clock ioremap failed");
    }
    sched::sleep(Duration::from_millis(15));
}

fn load_firmware_file(path: &str) -> Option<Vec<u8>> {
    let (file, _) = fs::ops::open(path, vibe_abi::fs::READ).ok()?;
    let size = file.stat().ok()?.size as usize;
    if !(16..=512 * 1024).contains(&size) {
        return None;
    }
    let mut buf = vec![0u8; size];
    let mut done = 0;
    while done < size {
        let n = file.read(&mut buf[done..]).ok()?;
        if n == 0 {
            break;
        }
        done += n;
    }
    buf.truncate(done);
    Some(buf)
}

fn upload_z2fw(fw: &[u8], cal_main: Option<&[u8]>, cal_prox: Option<&[u8]>) -> bool {
    if fw.len() < 8 || &fw[0..4] != Z2FW_MAGIC {
        warn!("apple-z2: invalid Z2FW magic");
        return false;
    }
    let mut off = 8usize;
    let mut scratch = [0u8; 64];
    while off + 8 <= fw.len() {
        let kind = le32(fw, off);
        let len = le32(fw, off + 4) as usize;
        off += 8;
        if off + len > fw.len() {
            warn!("apple-z2: truncated Z2FW record");
            return false;
        }
        let payload = &fw[off..off + len];
        off = (off + len + 3) & !3;

        match kind {
            CHUNK_RAW => {
                let mut rx = if len <= scratch.len() {
                    let ok = spi::transfer(payload, &mut scratch[..len]);
                    if !ok {
                        return false;
                    }
                    sched::sleep(Duration::from_millis(1));
                    continue;
                } else {
                    vec![0u8; len]
                };
                if !spi::transfer(payload, &mut rx) {
                    return false;
                }
                sched::sleep(Duration::from_millis(1));
            }
            CHUNK_BLOB_ACK => {
                if !send_blob_ack(payload) {
                    return false;
                }
            }
            CHUNK_CALIBRATION if payload.len() >= 12 => {
                let addr = le32(payload, 0);
                let max_len = le32(payload, 4) as usize;
                let provider = le32(payload, 8);
                let blob = match provider {
                    0 => cal_main,
                    9 => cal_prox,
                    _ => None,
                };
                if let Some(cal) = blob {
                    let slice = &cal[..cal.len().min(max_len)];
                    let pkt = build_cal_packet(addr, slice);
                    if !send_blob_ack(&pkt) {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    true
}

/// Physical address of the touch clock gate: the `clocks` node's `reg` is an offset inside the
/// PMGR block (`apple,t7000-touch-clock` under `power-management@...`).
fn touch_clock_pa(node: &dtb::Node<'_>) -> Option<u64> {
    let fdt = dtb::get();
    let clk = fdt.find_phandle(node.prop_u32("clocks")?)?;
    if !clk.is_compatible("apple,t7000-touch-clock") {
        return None;
    }
    let (off, _) = clk.reg().next()?;
    // Use the clock's actual PMGR parent rather than the first PMGR in the tree.
    let pmgr = fdt.nodes().find(|parent| {
        (parent.is_compatible("apple,t7000-pmgr") || parent.is_compatible("apple,pmgr"))
            && parent.children().any(|child| child.phandle() == clk.phandle())
    })?;
    let (base, _) = pmgr.reg().next()?;
    base.checked_add(off)
}

/// Initializes the iPhone 6 Z2 touchscreen after the VFS (`initrd`) is mounted.
pub fn init() {
    if !pinctrl::available() || !spi::available() {
        return;
    }
    let fdt = dtb::get();
    let Some((profile, node)) = TOUCH_PROFILES.iter().find_map(|profile| {
        fdt.find_compatible(profile.compatible).next().map(|node| (profile, node))
    }) else {
        return;
    };
    let width = node.prop_u32("touchscreen-size-x").unwrap_or(profile.width);
    let height = node.prop_u32("touchscreen-size-y").unwrap_or(profile.height);
    let reset_gpio = node
        .prop("reset-gpios")
        .and_then(|p| be32(p, 4))
        .unwrap_or(profile.reset_gpio);
    // `interrupts-extended = <&pinctrl GPIO FLAGS>`: the IRQ line is read as a GPIO.
    let irq_gpio = node
        .prop("interrupts-extended")
        .and_then(|p| be32(p, 4))
        .unwrap_or(profile.irq_gpio);
    let irq_mode = node
        .prop("interrupts-extended")
        .and_then(|p| be32(p, 8))
        .and_then(pinctrl::IrqMode::from_dt_flags);
    let clk_pa = touch_clock_pa(&node);
    let fw_name = node
        .prop_str("firmware-name")
        .unwrap_or(profile.firmware);
    let fw_path = alloc::format!("/lib/firmware/{fw_name}");

    let Some(fw) = load_firmware_file(&fw_path) else {
        warn!(
            "apple-z2: firmware {} not found in initrd (touch disabled; place private z2fw in local-firmware/)",
            fw_path
        );
        return;
    };

    let cal_main = node.prop("apple,z2-cal-blob");
    let cal_prox = node.prop("apple,z2-prox-cal-blob");
    info!(
        "apple-z2: Apple A8 {}x{}, fw {} bytes, cal={}B prox={}B",
        width,
        height,
        fw.len(),
        cal_main.map_or(0, |b| b.len()),
        cal_prox.map_or(0, |b| b.len())
    );

    enable_power_and_clock(reset_gpio, clk_pa);
    pinctrl::set_input(irq_gpio);
    spi::set_speed_hz(500_000);
    // `apple_z2_n61_info`: 1 ms chip-select setup, hold and inactive time on every transfer.
    spi::set_cs_delays_us(1000, 1000, 1000);

    // Exact `apple_z2_n61_boot` pre-reset exchanges while reset is STILL held LOW:
    let mut pre_rx = [0u8; 16];
    let _ = spi::transfer(&GEN1_PREAMBLE, &mut pre_rx[..2]);
    sched::sleep(Duration::from_millis(10));
    let _ = spi::transfer(&GEN1_CHECK, &mut pre_rx);

    // Release reset (output HIGH) and wait 15 ms before polling ROM readiness.
    pinctrl::set_output(reset_gpio, true);
    sched::sleep(Duration::from_millis(15));

    if !wait_rom_ready() {
        sched::sleep(Duration::from_secs(4));
    }
    if !upload_z2fw(&fw, cal_main, cal_prox) {
        warn!("apple-z2: firmware upload failed");
        return;
    }
    // `apple_z2_upload_firmware` (N61): 50 ms, then the report initialization below.
    sched::sleep(Duration::from_millis(50));

    let Some((sensor_min_x, sensor_max_x, sensor_min_y, sensor_max_y)) = init_reports() else {
        warn!("apple-z2: report initialization failed (touch disabled)");
        return;
    };
    info!(
        "apple-z2: sensor bounds x={}..{} y={}..{}",
        sensor_min_x, sensor_max_x, sensor_min_y, sensor_max_y
    );

    let dev_id = input::register_device(InputDeviceInfo {
        id: 0,
        kind: DeviceKind::Tablet,
        name: String::from("Apple iPhone 6 Touchscreen"),
        abs: [
            Some(AbsInfo {
                min: 0,
                max: width as i32 - 1,
                fuzz: 0,
                flat: 0,
                res: 0,
            }),
            Some(AbsInfo {
                min: 0,
                max: height as i32 - 1,
                fuzz: 0,
                flat: 0,
                res: 0,
            }),
        ],
        keys: 1,
        ids: (0x1c, 0x05ac, 0x0061, 1), // BUS_SPI, Apple, n61
    });

    let irq = irq_mode.is_some_and(|m| pinctrl::request_irq(irq_gpio, m, &TOUCH_EVENT));
    let _ = TOUCH.set(TouchState {
        dev_id,
        width,
        height,
        sensor_min_x,
        sensor_max_x,
        sensor_min_y,
        sensor_max_y,
        irq_gpio,
        irq,
    });
    info!(
        "apple-z2: touchscreen ready (dev {}, {})",
        dev_id,
        if irq { "interrupt driven" } else { "polling" }
    );
    let _ = sched::spawn("apple-z2", touch_thread);
}

// ---- Z2 command framing (OrchardLinux `apple_z2.c`, the N61 profile) ----

const CMD_SIZE: usize = 16;
const CMD_REPORT_INFO: u8 = 0xe3;
const CMD_CTRL_WRITE_SHORT: u8 = 0xe4;
const CMD_CTRL_READ_LONG: u8 = 0xe7;
const CMD_LAST: u8 = 0xe1;
const CMD_WAKE: u8 = 0xee;
const REPORT_SURFACE: u8 = 0xd9;
const SURFACE_DESCRIPTOR_SIZE: u16 = 16;
/// N61 `z2_inter_packet_delay_us`: the pause after every command transfer.
const INTER_PACKET: Duration = Duration::from_millis(1);

const FINGERS_OFFSET: usize = 24;
const NUM_FINGERS_OFFSET: usize = 16;
const FINGER_SIZE: usize = 30;
const TOUCH_STARTED: u8 = 3;
const TOUCH_MOVED: u8 = 4;

fn sum16(b: &[u8]) -> u16 {
    b.iter().fold(0u16, |a, &x| a.wrapping_add(x as u16))
}

/// Little-endian byte sum of all but the last two bytes, stored in those two.
fn put_checksum(buf: &mut [u8]) {
    let n = buf.len();
    let s = sum16(&buf[..n - 2]);
    buf[n - 2..].copy_from_slice(&s.to_le_bytes());
}

fn checksum_ok(buf: &[u8]) -> bool {
    let n = buf.len();
    n >= 2 && le16(buf, n - 2) == sum16(&buf[..n - 2])
}

/// One checksummed 16-byte command transfer; returns the reply.
fn cmd_xfer(mut tx: [u8; CMD_SIZE]) -> Option<[u8; CMD_SIZE]> {
    put_checksum(&mut tx);
    let mut rx = [0u8; CMD_SIZE];
    let ok = spi::transfer(&tx, &mut rx);
    sched::sleep(INTER_PACKET);
    ok.then_some(rx)
}

fn z2_cmd(cmd: u8, report: u8) -> Option<[u8; CMD_SIZE]> {
    let mut tx = [0u8; CMD_SIZE];
    tx[0] = cmd;
    tx[1] = report;
    cmd_xfer(tx)
}

/// `apple_z2_write_report_locked`: CTRL_WRITE_SHORT, then LAST.
fn write_report(report: u8, data: &[u8]) -> bool {
    if data.len() > 11 {
        return false;
    }
    let mut tx = [0u8; CMD_SIZE];
    tx[0] = CMD_CTRL_WRITE_SHORT;
    tx[1] = report;
    tx[2] = data.len() as u8;
    tx[3..3 + data.len()].copy_from_slice(data);
    cmd_xfer(tx).is_some() && z2_cmd(CMD_LAST, 0).is_some()
}

/// `apple_z2_read_report_info_locked`: REPORT_INFO twice; the second reply holds the answer.
fn report_info(report: u8) -> Option<(u8, u16)> {
    let _ = z2_cmd(CMD_REPORT_INFO, report)?;
    let rx = z2_cmd(CMD_REPORT_INFO, report)?;
    if rx[0] != CMD_REPORT_INFO || rx[1] != report || !checksum_ok(&rx) {
        warn!("apple-z2: report {:02x} info: bad reply {:02x?}", report, &rx[..6]);
        return None;
    }
    Some((rx[2], le16(&rx, 3)))
}

/// `apple_z2_read_report_locked` for a long report: the CTRL_READ_LONG command, then the
/// N61 data phase (`apple_z2_n61_long_read_request`, which keeps the phase-0 checksum).
fn read_report_long(report: u8, len: u16) -> Option<Vec<u8>> {
    let mut tx = [0u8; CMD_SIZE];
    tx[0] = CMD_CTRL_READ_LONG;
    tx[1] = report;
    tx[3..5].copy_from_slice(&len.to_le_bytes());
    let _ = cmd_xfer(tx)?;

    let n = len as usize + 5;
    let mut req = vec![0u8; n];
    req[0] = CMD_CTRL_READ_LONG;
    req[1] = report;
    req[2] = 1;
    req[3..5].copy_from_slice(&len.to_le_bytes());
    let sum = (CMD_CTRL_READ_LONG as u16)
        .wrapping_add(report as u16)
        .wrapping_add(len & 0xff)
        .wrapping_add(len >> 8);
    req[n - 2..].copy_from_slice(&sum.to_le_bytes());
    let mut rx = vec![0u8; n];
    let ok = spi::transfer(&req, &mut rx);
    sched::sleep(INTER_PACKET);
    if !ok || rx[0] != CMD_CTRL_READ_LONG || rx[1] != report || rx[2] > 1 || !checksum_ok(&rx) {
        warn!("apple-z2: report {:02x} read: bad reply {:02x?}", report, &rx[..6]);
        return None;
    }
    Some(rx)
}

/// `apple_z2_n61_init_locked`: wake the firmware, read the surface descriptor, then the
/// reports that start the touch stream. Returns the sensor bounds.
fn init_reports() -> Option<(i32, i32, i32, i32)> {
    z2_cmd(CMD_WAKE, 0)?;
    let (status, len) = report_info(REPORT_SURFACE)?;
    if status != 0 || len != SURFACE_DESCRIPTOR_SIZE {
        return None;
    }
    let rx = read_report_long(REPORT_SURFACE, len)?;
    // `apple_z2_set_surface`: width, height (LE32), then min_x, min_y, max_x, max_y (LE16).
    let d = &rx[3..3 + SURFACE_DESCRIPTOR_SIZE as usize];
    let width = le32(d, 0);
    let height = le32(d, 4);
    let min_x = le16(d, 8) as i16 as i32;
    let min_y = le16(d, 10) as i16 as i32;
    let max_x = le16(d, 12) as i16 as i32;
    let max_y = le16(d, 14) as i16 as i32;
    if width == 0 || height == 0 || max_x <= min_x || max_y <= min_y {
        return None;
    }
    let ok9d = write_report(0x9d, &[1, 0, 0, 0, 0, 0, 0, 0]);
    let okbf = write_report(0xbf, &[0x9d, 0x81, 0x09, 0]);
    let okaf = write_report(0xaf, &[0]);
    (ok9d && okbf && okaf).then_some((min_x, max_x, min_y, max_y))
}

/// `apple_z2_scale_iphone7_coord`: sensor units to `0..=pixels`.
fn scale_coord(v: i32, min: i32, max: i32, pixels: i32) -> i32 {
    let num = (v - min) as i64;
    let den = (max - min).max(1) as i64;
    if num <= 0 {
        0
    } else if num >= den {
        pixels
    } else {
        ((num * pixels as i64 + den / 2) / den) as i32
    }
}

enum Packet {
    /// The report queue is empty (the tag advances).
    Empty,
    /// A control reply or no data yet: not a frame, the tag stays.
    NotAFrame,
    /// A valid frame; its report is at `buf[5..5 + len]` (the tag advances).
    Frame(usize),
}

/// `apple_z2_read_packet` for N61: a 16-byte header phase (`0xeb`, tag), then a data phase
/// acknowledging the queued report, validated like `apple_z2_gen2_packet_valid`.
fn read_packet(tag: u8, buf: &mut Vec<u8>) -> Option<Packet> {
    let mut hdr_tx = [0u8; CMD_SIZE];
    hdr_tx[0] = CMD_READ_INT_DATA;
    hdr_tx[1] = tag;
    put_checksum(&mut hdr_tx);
    let mut hdr = [0u8; CMD_SIZE];
    let ok = spi::transfer(&hdr_tx, &mut hdr);
    sched::sleep(INTER_PACKET);
    if !ok || !checksum_ok(&hdr) {
        return None;
    }
    if hdr[0] != REPLY_INT_DATA {
        return Some(Packet::NotAFrame);
    }
    let payload_len = le16(&hdr, 1) as usize;
    if payload_len == 0 {
        return Some(Packet::Empty);
    }
    let wire_len = (payload_len + 5).max(16);
    if wire_len > 8192 {
        return None;
    }
    // `apple_z2_n61_interrupt_request`: phase 1 in the sum, the sum at the wire tail.
    let mut req = vec![0u8; wire_len];
    req[0] = CMD_READ_INT_DATA;
    req[1] = tag;
    req[2] = 1;
    let sum = (CMD_READ_INT_DATA as u16) + tag as u16 + 1;
    req[wire_len - 2..].copy_from_slice(&sum.to_le_bytes());
    buf.clear();
    buf.resize(wire_len, 0);
    if !spi::transfer(&req, buf) {
        return None;
    }
    if buf[0] == 0 || (buf[0] == CMD_LAST && checksum_ok(&buf[..16])) {
        return Some(Packet::NotAFrame);
    }
    // Frame: [0xea|0xeb, tag, len LE16, header check, payload (len - 2), payload sum LE16].
    let plen = le16(buf, 2) as usize;
    let hdr_sum = buf[..5].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    if hdr_sum != 0 || buf[0] & 0xfe != 0xea || buf[1] != tag || plen < 2 || plen + 5 > wire_len {
        return Some(Packet::NotAFrame);
    }
    if le16(buf, 5 + plen - 2) != sum16(&buf[5..5 + plen - 2]) {
        return Some(Packet::NotAFrame);
    }
    Some(Packet::Frame(plen - 2))
}

fn mk_ev(st: &TouchState, now: u64, ev_type: u16, code: u16, value: i32) -> InputEvent {
    InputEvent {
        time_ns: now,
        device: st.dev_id,
        kind: DeviceKind::Tablet as u8,
        ev_type,
        code,
        _reserved: 0,
        value,
        raw: value,
    }
}

/// First active contact of a report (`apple_z2_parse_touches`, N61 layout), in pixels.
fn first_contact(st: &TouchState, msg: &[u8]) -> Option<(i32, i32)> {
    if msg.len() <= NUM_FINGERS_OFFSET || msg.len() < FINGERS_OFFSET {
        return None;
    }
    let nfingers = msg[NUM_FINGERS_OFFSET] as usize;
    if nfingers > (msg.len() - FINGERS_OFFSET) / FINGER_SIZE {
        return None;
    }
    (0..nfingers).find_map(|i| {
        let f = &msg[FINGERS_OFFSET + i * FINGER_SIZE..];
        if f[1] != TOUCH_STARTED && f[1] != TOUCH_MOVED {
            return None;
        }
        let max_x = st.width as i32 - 1;
        let max_y = st.height as i32 - 1;
        let x = scale_coord(le16(f, 4) as i16 as i32, st.sensor_min_x, st.sensor_max_x, max_x);
        let y = scale_coord(le16(f, 6) as i16 as i32, st.sensor_min_y, st.sensor_max_y, max_y);
        Some((x, max_y - y))
    })
}

fn touch_thread() {
    let Some(st) = TOUCH.get() else { return };
    let mut buf = Vec::with_capacity(2048);
    let mut tag: u8 = 1;
    let mut touching = false;

    loop {
        // GPIO3 is active-low while reports are queued.
        if pinctrl::get_pin(st.irq_gpio) {
            if st.irq {
                // Reset before re-reading the level at the top: an edge in between sets the
                // event again and the level read sees the line low.
                TOUCH_EVENT.wait_timeout(IRQ_RECHECK);
                TOUCH_EVENT.reset();
            } else {
                sched::sleep(Duration::from_millis(8));
            }
            continue;
        }
        for _ in 0..4 {
            let Some(pkt) = read_packet(tag, &mut buf) else {
                sched::sleep(Duration::from_millis(2));
                break;
            };
            let len = match pkt {
                Packet::Empty => {
                    tag = if tag == 1 { 2 } else { 1 };
                    break;
                }
                Packet::NotAFrame => {
                    sched::sleep(Duration::from_millis(2));
                    break;
                }
                Packet::Frame(len) => len,
            };
            tag = if tag == 1 { 2 } else { 1 };
            let now = time::now_ns();
            let mut evs = Vec::with_capacity(4);
            match first_contact(st, &buf[5..5 + len]) {
                Some((x, y)) => {
                    evs.push(mk_ev(st, now, ev::EV_ABS, ev::ABS_X, x));
                    evs.push(mk_ev(st, now, ev::EV_ABS, ev::ABS_Y, y));
                    if !touching {
                        touching = true;
                        evs.push(mk_ev(st, now, ev::EV_KEY, ev::BTN_LEFT, 1));
                    }
                }
                None if touching => {
                    touching = false;
                    evs.push(mk_ev(st, now, ev::EV_KEY, ev::BTN_LEFT, 0));
                }
                None => {}
            }
            if !evs.is_empty() {
                evs.push(mk_ev(st, now, ev::EV_SYN, ev::SYN_REPORT, 0));
                input::publish(&evs);
            }
            if pinctrl::get_pin(st.irq_gpio) {
                break;
            }
        }
    }
}
