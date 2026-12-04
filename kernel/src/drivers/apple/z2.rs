//! Apple Z2 Gen1 capacitive touchscreen driver (`apple,n61-touchscreen`).
//!
//! Hardware sequence for iPhone 6 (`n61`, Apple A8 T7000):
//! 1. Enable Chestnut analog HV rail (`I2C0 0x27` reg `0x05` bit 4) + 1 ms settle
//! 2. Enable D2186 PMIC touch core rail (`I2C0 0x74` reg `0x0085` bit 1)
//! 3. Enable PMGR touch clock (`0x2_0e01_e000`, 32.768 kHz)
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
use crate::sync::Once;
use crate::{dtb, fs, info, mm, sched, time, warn};

const Z2FW_MAGIC: &[u8; 4] = b"Z2FW";
const CHUNK_RAW: u32 = 0;
const CHUNK_BLOB_ACK: u32 = 1;
const CHUNK_CALIBRATION: u32 = 6;

const N61_SPI_CHUNK: usize = 4096;
const ACK_BYTES: [u8; 2] = [0x1a, 0xa1];

const CMD_READ_INT_DATA: u8 = 0xeb;
const REPLY_INT_DATA: u8 = 0xe1;

const TOUCH_IRQ_GPIO: u32 = 3;
const TOUCH_RESET_GPIO: u32 = 2;

struct TouchState {
    dev_id: u8,
    width: u32,
    height: u32,
    sensor_min_x: i32,
    sensor_max_x: i32,
    sensor_min_y: i32,
    sensor_max_y: i32,
    irq_gpio: u32,
}

static TOUCH: Once<TouchState> = Once::new();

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

const N61_PREAMBLE: [u8; 2] = [0x19, 0xc1];
const N61_CHECK: [u8; 16] = [
    0x1a, 0xa1, 0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1,
    0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1, 0x18, 0xe1,
];

fn is_rom_word_valid(w: u16) -> bool {
    matches!(w, 0x18e1 | 0x1aa1 | 0x1f01 | 0x4879 | 0x4969 | 0x4ad1 | 0x4bc1)
}

fn wait_rom_ready() -> bool {
    let mut rx = [0u8; 16];
    for _ in 0..50 {
        if spi::transfer(&N61_CHECK, &mut rx) {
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

fn enable_power_and_clock(reset_gpio: u32) {
    // Hold reset LOW (asserted) while powering rails and clock (`apple_z2_n61_power_on`).
    pinctrl::set_output(reset_gpio, false);

    // 1. Chestnut touch HV analog supply (I2C0 0x27 reg 0x05 bit 4), preserve bits 0..2
    if let Some(v) = i2c::read_reg8(0x27, 0x05) {
        let _ = i2c::write_reg8(0x27, 0x05, v | (1 << 4));
        sched::sleep(Duration::from_millis(2));
    }
    // 2. D2186 PMIC touch core supply (I2C0 0x74 reg 0x0085 bit 1)
    if let Some(v) = i2c::read_reg16(0x74, 0x0085) {
        let _ = i2c::write_reg16(0x74, 0x0085, v | (1 << 1));
    }
    sched::sleep(Duration::from_millis(5));

    // 3. PMGR T7000 touch 32.768 kHz clock at 0x2_0e01_e000:
    //    BIT(31) = DISABLE (must clear!), BIT(19) = ENABLE, BIT(18) = BUSY, bits 9:0 = divider.
    //    24 MHz / 32768 Hz = 732.
    if let Ok(clk) = mm::ioremap(0x2_0e01_e000, 0x1000) {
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
    }
    sched::sleep(Duration::from_millis(15));
}

fn load_firmware_file(path: &str) -> Option<Vec<u8>> {
    let (file, _) = fs::ops::open(path, vibe_abi::fs::READ).ok()?;
    let size = file.stat().ok()?.size as usize;
    if size < 16 || size > 512 * 1024 {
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

/// Initializes the iPhone 6 Z2 touchscreen after the VFS (`initrd`) is mounted.
pub fn init() {
    if !pinctrl::available() || !spi::available() {
        return;
    }
    let fdt = dtb::get();
    let Some(node) = fdt.find_compatible("apple,n61-touchscreen").next() else {
        return;
    };
    let width = node.prop_u32("touchscreen-size-x").unwrap_or(750);
    let height = node.prop_u32("touchscreen-size-y").unwrap_or(1334);
    let reset_gpio = node
        .prop("reset-gpios")
        .and_then(|p| be32(p, 4))
        .unwrap_or(TOUCH_RESET_GPIO);
    let fw_name = node
        .prop_str("firmware-name")
        .unwrap_or("apple/n61-fwstart.z2fw");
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
        "apple-z2: n61 {}x{}, fw {} bytes, cal={}B prox={}B",
        width,
        height,
        fw.len(),
        cal_main.map_or(0, |b| b.len()),
        cal_prox.map_or(0, |b| b.len())
    );

    enable_power_and_clock(reset_gpio);
    pinctrl::set_input(TOUCH_IRQ_GPIO);
    spi::set_speed_hz(500_000);

    // Exact `apple_z2_n61_boot` pre-reset exchanges while reset is STILL held LOW:
    let mut pre_rx = [0u8; 16];
    let _ = spi::transfer(&N61_PREAMBLE, &mut pre_rx[..2]);
    sched::sleep(Duration::from_millis(10));
    let _ = spi::transfer(&N61_CHECK, &mut pre_rx);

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
    sched::sleep(Duration::from_millis(25));

    // Query surface descriptor (report 0xd9, 16 bytes) for exact sensor bounds; fallback to n61 defaults.
    let (sensor_min_x, sensor_max_x, sensor_min_y, sensor_max_y) =
        query_surface_descriptor().unwrap_or((0, 5800, 0, 10400));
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

    let _ = TOUCH.set(TouchState {
        dev_id,
        width,
        height,
        sensor_min_x,
        sensor_max_x,
        sensor_min_y,
        sensor_max_y,
        irq_gpio: TOUCH_IRQ_GPIO,
    });
    info!("apple-z2: touchscreen ready (dev {})", dev_id);
    let _ = sched::spawn("apple-z2", touch_thread);
}

/// Queries report `0xd9` (16-byte surface descriptor) using N61 long-read framing (`0xe7`).
fn query_surface_descriptor() -> Option<(i32, i32, i32, i32)> {
    let size: u16 = 16;
    let report: u8 = 0xd9;
    let sum: u16 = 0xe7u16 + report as u16 + (size & 0xff) + (size >> 8);
    let mut tx = [0u8; 21];
    let mut rx = [0u8; 21];
    tx[0] = 0xe7;
    tx[1] = report;
    tx[2] = 1;
    tx[3] = (size & 0xff) as u8;
    tx[4] = (size >> 8) as u8;
    tx[19] = (sum & 0xff) as u8;
    tx[20] = (sum >> 8) as u8;

    for _ in 0..5 {
        if spi::transfer(&tx, &mut rx) && rx[0] == 0xe7 && rx[1] == report {
            let d = &rx[3..19];
            let min_x = le16(d, 8) as i16 as i32;
            let min_y = le16(d, 10) as i16 as i32;
            let max_x = le16(d, 12) as i16 as i32;
            let max_y = le16(d, 14) as i16 as i32;
            if max_x > min_x && max_y > min_y {
                return Some((min_x, max_x, min_y, max_y));
            }
        }
        sched::sleep(Duration::from_millis(10));
    }
    None
}

fn scale_coord(v: i32, min: i32, max: i32, out_max: i32) -> i32 {
    let span = (max - min).max(1) as i64;
    let clamped = (v - min).clamp(0, max - min) as i64;
    ((clamped * out_max as i64 + span / 2) / span).clamp(0, out_max as i64) as i32
}

/// Gen1 2-phase `0xeb` packet read matching `apple_z2_read_packet` for N61:
/// - Phase 1 (header): 16 bytes `[0xeb, tag, 0, ..., sum_lo, sum_hi]` -> reply `[0xe1, len_lo, len_hi, ...]`
/// - Phase 2 (data): `max(16, len + 5)` bytes `[0xeb, tag, 1, ..., sum_lo, sum_hi]` -> payload at `out[3..3+len]`
/// Returns `Some((payload_len, queue_empty))`.
fn read_gen1_packet(tag: u8, out: &mut [u8]) -> Option<(usize, bool)> {
    let mut hdr_tx = [0u8; 16];
    let mut hdr_rx = [0u8; 16];
    hdr_tx[0] = CMD_READ_INT_DATA;
    hdr_tx[1] = tag;
    let sum: u16 = CMD_READ_INT_DATA as u16 + tag as u16;
    hdr_tx[14] = (sum & 0xff) as u8;
    hdr_tx[15] = (sum >> 8) as u8;

    if !spi::transfer(&hdr_tx, &mut hdr_rx) {
        return None;
    }
    if hdr_rx[0] != REPLY_INT_DATA {
        return None;
    }
    let payload_len = le16(&hdr_rx, 1) as usize;
    if payload_len == 0 {
        return Some((0, true));
    }
    let wire_len = (payload_len + 5).max(16);
    if wire_len > out.len() {
        return None;
    }

    let mut tx = vec![0u8; wire_len];
    tx[0] = CMD_READ_INT_DATA;
    tx[1] = tag;
    tx[2] = 1;
    let dsum: u16 = CMD_READ_INT_DATA as u16 + tag as u16 + 1;
    tx[wire_len - 2] = (dsum & 0xff) as u8;
    tx[wire_len - 1] = (dsum >> 8) as u8;

    if !spi::transfer(&tx, &mut out[..wire_len]) {
        return None;
    }
    Some((payload_len, false))
}

fn touch_thread() {
    let Some(st) = TOUCH.get() else { return };
    let mut buf = vec![0u8; 2048];
    let mut tag: u8 = 1;
    let mut touching = false;

    loop {
        // GPIO3 is active-low while reports are queued.
        if pinctrl::get_pin(st.irq_gpio) {
            sched::sleep(Duration::from_millis(8));
            continue;
        }
        for _ in 0..4 {
            if pinctrl::get_pin(st.irq_gpio) {
                break;
            }
            let Some((payload_len, empty)) = read_gen1_packet(tag, &mut buf) else {
                break;
            };
            tag = if tag == 1 { 2 } else { 1 };
            if empty || payload_len < 24 || 3 + payload_len > buf.len() {
                if empty {
                    break;
                }
                continue;
            }
            let msg = &buf[3..3 + payload_len];
            let nfingers = msg[16] as usize;
            let now = time::now_ns();

            let mut active_pos: Option<(i32, i32)> = None;
            for i in 0..nfingers.min(10) {
                let off = 24 + i * 30;
                if off + 30 > msg.len() {
                    break;
                }
                let state = msg[off + 1];
                let raw_x = le16(msg, off + 4) as i16 as i32;
                let raw_y = le16(msg, off + 6) as i16 as i32;
                // Active contact states in Z2: 3 (started) or 4 (moved).
                if state == 3 || state == 4 {
                    let x = scale_coord(raw_x, st.sensor_min_x, st.sensor_max_x, st.width as i32 - 1);
                    let y_raw = scale_coord(raw_y, st.sensor_min_y, st.sensor_max_y, st.height as i32 - 1);
                    let y = (st.height as i32 - 1) - y_raw;
                    active_pos = Some((x, y));
                    break;
                }
            }

            let mut evs = Vec::with_capacity(4);
            if let Some((x, y)) = active_pos {
                evs.push(InputEvent {
                    time_ns: now,
                    device: st.dev_id,
                    kind: DeviceKind::Tablet as u8,
                    ev_type: ev::EV_ABS,
                    code: ev::ABS_X,
                    _reserved: 0,
                    value: x,
                    raw: x,
                });
                evs.push(InputEvent {
                    time_ns: now,
                    device: st.dev_id,
                    kind: DeviceKind::Tablet as u8,
                    ev_type: ev::EV_ABS,
                    code: ev::ABS_Y,
                    _reserved: 0,
                    value: y,
                    raw: y,
                });
                if !touching {
                    touching = true;
                    evs.push(InputEvent {
                        time_ns: now,
                        device: st.dev_id,
                        kind: DeviceKind::Tablet as u8,
                        ev_type: ev::EV_KEY,
                        code: ev::BTN_LEFT,
                        _reserved: 0,
                        value: 1,
                        raw: 1,
                    });
                }
            } else if touching {
                touching = false;
                evs.push(InputEvent {
                    time_ns: now,
                    device: st.dev_id,
                    kind: DeviceKind::Tablet as u8,
                    ev_type: ev::EV_KEY,
                    code: ev::BTN_LEFT,
                    _reserved: 0,
                    value: 0,
                    raw: 0,
                });
            }

            if !evs.is_empty() {
                evs.push(InputEvent {
                    time_ns: now,
                    device: st.dev_id,
                    kind: DeviceKind::Tablet as u8,
                    ev_type: ev::EV_SYN,
                    code: ev::SYN_REPORT,
                    _reserved: 0,
                    value: 0,
                    raw: 0,
                });
                input::publish(&evs);
            }
        }
    }
}
