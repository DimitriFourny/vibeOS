//! Apple iPhone 6 (`n61`) Broadcom BCM4345B0 Bluetooth bring-up over S5L UART (`serial1`).
//!
//! Opt-in via bootargs `bt=on btmod=MUR|TDK|USI`. When `bt=off` (the default), `init()` returns
//! immediately without touching hardware or spawning threads.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use super::pinctrl;
use super::s5l_uart::{self, BtUartConfig, GpioSpec, S5lUartDriver, UartIo};
use crate::time::Instant;
use crate::{bootargs, fs, info, sched, warn};
use vibe_bt::BdAddr;
use vibe_bt::hcd::{self, MAX_HCD_SIZE};
use vibe_bt::hci::{self, Command, Event, LocalVersion};
use vibe_bt::host::{Host, HostConfig, HostEvent, HostState};
use vibe_bt::pairing::MemoryLinkKeyStore;

const TARGET_BT_BAUD: u32 = 921_600;
const WRITE_INQUIRY_MODE_OCF: u16 = 0x0045;
const INQUIRY_MODE_RSSI_EIR: u8 = 0x02;
const INQUIRY_LENGTH_10S: u8 = 8; // 8 * 1.28 s = 10.24 s
const MAX_TRACKED_PEERS: usize = 64;

/// Controls the BCM4345B0 `BT_REG_ON` / shutdown PMIC GPIO line.
fn power(line: u32, active_low: bool, on: bool) -> Result<(), &'static str> {
    let high = if active_low { !on } else { on };
    super::d2186_gpio::set_output(line, high).map_err(|e| match e {
        super::d2186_gpio::GpioError::InvalidLine => "d2186_gpio: invalid line",
        super::d2186_gpio::GpioError::ReservedLine => "d2186_gpio: reserved line",
        super::d2186_gpio::GpioError::MissingController => "d2186_gpio: missing controller",
        super::d2186_gpio::GpioError::MissingPmic => "d2186_gpio: missing PMIC",
        super::d2186_gpio::GpioError::MissingReservedRanges => {
            "d2186_gpio: missing reserved ranges"
        }
        super::d2186_gpio::GpioError::ReadFailed => "d2186_gpio: read failed",
        super::d2186_gpio::GpioError::WriteFailed => "d2186_gpio: write failed",
        super::d2186_gpio::GpioError::ReadbackMismatch => "d2186_gpio: readback mismatch",
    })
}

/// Starts Bluetooth bring-up on a dedicated kernel thread when `bt=on` is present in bootargs.
pub fn init() {
    if bootargs::value("bt") != Some("on") {
        return;
    }
    if let Err(err) = sched::spawn("apple-bt", bt_main) {
        warn!("apple-bt: failed to spawn bring-up thread: {:?}", err);
    }
}

#[derive(Clone)]
struct DiscoveredPeer {
    bd_addr: BdAddr,
    page_scan_repetition_mode: u8,
    class_of_device: [u8; 3],
    clock_offset: u16,
    rssi: Option<i8>,
    name: Option<String>,
}

#[cfg_attr(not(feature = "selftest"), allow(dead_code))]
struct ScanSummary {
    version: LocalVersion,
    bd_addr: BdAddr,
    peers: Vec<DiscoveredPeer>,
}

fn bt_main() {
    info!("apple-bt: [stage=boot] starting BCM4345B0 bring-up");

    let Some(module) = bootargs::value("btmod") else {
        warn!("apple-bt: [stage=btmod] boot argument btmod=MUR|TDK|USI is required; stopping");
        return;
    };
    let Ok(filename) = hcd::select_hcd_filename(module) else {
        warn!(
            "apple-bt: [stage=btmod] invalid btmod={}; required btmod=MUR|TDK|USI; stopping",
            module
        );
        return;
    };
    info!("apple-bt: [stage=btmod] selected firmware {}", filename);

    let fw_path = format!("/lib/firmware/brcm/{filename}");
    let Some(hcd_bytes) = read_firmware(&fw_path) else {
        warn!(
            "apple-bt: [stage=firmware] failed to read {}; stopping",
            fw_path
        );
        return;
    };
    info!(
        "apple-bt: [stage=firmware] loaded {} ({} bytes)",
        fw_path,
        hcd_bytes.len()
    );

    let (uart, bt_cfg) = match s5l_uart::init_bluetooth_uart() {
        Ok(v) => v,
        Err(reason) => {
            warn!("apple-bt: [stage=uart] {}: stopping", reason);
            return;
        }
    };
    info!(
        "apple-bt: [stage=uart] initialized S5L UART at {} baud",
        bt_cfg.initial_baud
    );

    let Some(shutdown_gpio) = bt_cfg.shutdown_gpio else {
        warn!("apple-bt: [stage=power] missing shutdown-gpios in DT; shutting down UART");
        deassert_wakeup(bt_cfg.device_wakeup_gpio);
        uart.shutdown();
        return;
    };

    if let Err(reason) = power(shutdown_gpio.pin, shutdown_gpio.active_low, true) {
        warn!("apple-bt: [stage=power] {}: powering off", reason);
        cleanup(uart, &bt_cfg);
        return;
    }
    sched::sleep(Duration::from_millis(100));
    pulse_wakeup(bt_cfg.device_wakeup_gpio);
    info!("apple-bt: [stage=power] radio powered on (100 ms settle) and wakeup pulsed");

    match run_bt_session(uart, &hcd_bytes) {
        Ok(summary) => {
            info!(
                "apple-bt: [stage=done] complete (local {}, {} peers discovered)",
                summary.bd_addr,
                summary.peers.len()
            );
        }
        Err((stage, reason)) => {
            warn!("apple-bt: [stage={}] failed: {}", stage, reason);
        }
    }

    cleanup(uart, &bt_cfg);
    info!("apple-bt: [stage=shutdown] powered off and UART IRQ disabled");
}

fn pulse_wakeup(wakeup: Option<GpioSpec>) {
    let Some(wk) = wakeup else {
        return;
    };
    if !pinctrl::is_this_controller(wk.phandle) {
        warn!("apple-bt: [stage=power] device-wakeup-gpios phandle mismatch");
        return;
    }
    pinctrl::set_output(wk.pin, wk.active_low);
    sched::sleep(Duration::from_millis(5));
    pinctrl::set_output(wk.pin, !wk.active_low);
    sched::sleep(Duration::from_millis(10));
}

fn deassert_wakeup(wakeup: Option<GpioSpec>) {
    let Some(wk) = wakeup else {
        return;
    };
    if pinctrl::is_this_controller(wk.phandle) {
        pinctrl::set_output(wk.pin, wk.active_low);
    }
}

fn cleanup<I: UartIo>(uart: &S5lUartDriver<I>, bt_cfg: &BtUartConfig) {
    deassert_wakeup(bt_cfg.device_wakeup_gpio);
    if let Some(sd) = bt_cfg.shutdown_gpio {
        let _ = power(sd.pin, sd.active_low, false);
    }
    uart.shutdown();
}

fn read_firmware(path: &str) -> Option<Vec<u8>> {
    let (file, _) = fs::ops::open(path, vibe_abi::fs::READ).ok()?;
    let size = usize::try_from(file.stat().ok()?.size).ok()?;
    if size == 0 || size > MAX_HCD_SIZE {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).ok()?;
    bytes.resize(size, 0);
    let mut done = 0;
    while done < size {
        let n = file.read(&mut bytes[done..]).ok()?;
        if n == 0 {
            break;
        }
        done += n;
    }
    bytes.truncate(done);
    (!bytes.is_empty()).then_some(bytes)
}

fn parse_eir_name(eir: &[u8]) -> Option<String> {
    let mut pos = 0;
    let mut shortened: Option<String> = None;
    while pos < eir.len() {
        let len = eir[pos] as usize;
        if len == 0 {
            break;
        }
        let end = pos + 1 + len;
        if end > eir.len() {
            break;
        }
        let ad_type = eir[pos + 1];
        let payload = &eir[pos + 2..end];
        if ad_type == 0x09 || ad_type == 0x08 {
            let trimmed_len = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
            let decoded = String::from_utf8_lossy(&payload[..trimmed_len]).into_owned();
            if ad_type == 0x09 {
                return Some(decoded);
            }
            if shortened.is_none() {
                shortened = Some(decoded);
            }
        }
        pos = end;
    }
    shortened
}

fn record_peer(peers: &mut Vec<DiscoveredPeer>, dev: vibe_bt::host::DiscoveredDevice) {
    let eir_name = dev.eir_data.as_deref().and_then(parse_eir_name);
    let cod = dev.class_of_device;
    info!(
        "apple-bt: [stage=inquiry] found {} cod={:02x}{:02x}{:02x} rssi={:?} name={:?}",
        dev.bd_addr,
        cod[2],
        cod[1],
        cod[0],
        dev.rssi,
        eir_name.as_deref()
    );
    if let Some(existing) = peers.iter_mut().find(|p| p.bd_addr == dev.bd_addr) {
        existing.page_scan_repetition_mode = dev.page_scan_repetition_mode;
        existing.class_of_device = dev.class_of_device;
        existing.clock_offset = dev.clock_offset;
        if dev.rssi.is_some() {
            existing.rssi = dev.rssi;
        }
        if eir_name.is_some() {
            existing.name = eir_name;
        }
        return;
    }
    if peers.len() < MAX_TRACKED_PEERS {
        peers.push(DiscoveredPeer {
            bd_addr: dev.bd_addr,
            page_scan_repetition_mode: dev.page_scan_repetition_mode,
            class_of_device: dev.class_of_device,
            clock_offset: dev.clock_offset,
            rssi: dev.rssi,
            name: eir_name,
        });
    }
}

fn drive_until<I: UartIo>(
    uart: &S5lUartDriver<I>,
    host: &mut Host,
    keys: &mut MemoryLinkKeyStore,
    start: Instant,
    stage: &'static str,
    timeout: Duration,
    mut on_event: impl FnMut(HostEvent) -> Result<bool, (&'static str, &'static str)>,
) -> Result<(), (&'static str, &'static str)> {
    let stage_deadline = Instant::now() + timeout;
    let mut rx_buf = [0u8; 512];

    loop {
        let now_ms = Instant::now().saturating_duration_since(start).as_millis() as u64;
        if host.tick(now_ms).is_err() {
            return Err((stage, "host timer/command timeout"));
        }

        // CRITICAL: Drain `host.next_event()` BEFORE calling `host.take_tx()` so
        // `HostEvent::BaudrateUpdated` switches the UART baud rate before `ReadLocalVersion` is sent.
        let mut finished = false;
        while let Some(ev) = host.next_event() {
            match ev {
                HostEvent::BaudrateUpdated(baud) => {
                    info!("apple-bt: [stage=baudrate] switching UART to {} baud", baud);
                    uart.set_baud(baud, Instant::now() + Duration::from_secs(2))
                        .map_err(|reason| ("baudrate", reason))?;
                    sched::sleep(Duration::from_millis(10));
                }
                other => {
                    if on_event(other)? {
                        finished = true;
                    }
                }
            }
        }

        let tx = host.take_tx();
        if !tx.is_empty() {
            uart.write_all(&tx, Instant::now() + Duration::from_secs(5))
                .map_err(|reason| (stage, reason))?;
        }

        if finished {
            return Ok(());
        }
        if let HostState::Failed(_) = host.state() {
            return Err((stage, "host state machine failed"));
        }

        let now = Instant::now();
        if now >= stage_deadline {
            return Err((stage, "stage deadline expired"));
        }

        let mut wait_until = stage_deadline.min(now + Duration::from_millis(200));
        if let Some(dl_ms) = host.next_deadline() {
            let dl_inst = start + Duration::from_millis(dl_ms);
            if dl_inst <= now {
                continue;
            }
            wait_until = wait_until.min(dl_inst);
        }

        let n = uart.read_timeout(&mut rx_buf, wait_until);
        if n > 0 {
            let rx_ms = Instant::now().saturating_duration_since(start).as_millis() as u64;
            if host.feed_rx(&rx_buf[..n], rx_ms, keys).is_err() {
                return Err((stage, "HCI event handling failed"));
            }
        }
    }
}

fn run_bt_session<I: UartIo>(
    uart: &S5lUartDriver<I>,
    hcd_bytes: &[u8],
) -> Result<ScanSummary, (&'static str, &'static str)> {
    let start = Instant::now();
    let cfg = HostConfig {
        target_baudrate: Some(TARGET_BT_BAUD),
        ..HostConfig::default()
    };
    let mut host = Host::new(cfg);
    let mut keys = MemoryLinkKeyStore::default();

    info!("apple-bt: [stage=patchram] starting HCI Reset + PatchRAM + baudrate bring-up");
    host.power_on(Some(hcd_bytes), 0)
        .map_err(|_| ("patchram", "Host::power_on rejected firmware"))?;

    let mut ready_info: Option<(LocalVersion, BdAddr)> = None;
    drive_until(
        uart,
        &mut host,
        &mut keys,
        start,
        "patchram",
        Duration::from_secs(30),
        |ev| {
            if let HostEvent::Ready {
                version,
                bd_addr,
                buffer_size,
            } = ev
            {
                info!(
                    "apple-bt: [stage=ready] bd_addr={} hci_ver={} hci_sub={:#06x} lmp_ver={} company={:#06x} lmp_sub={:#06x} acl_mtu={} acl_pkts={}",
                    bd_addr,
                    version.hci_version,
                    version.hci_subversion,
                    version.lmp_version,
                    version.company_id,
                    version.lmp_subversion,
                    buffer_size.acl_data_packet_len,
                    buffer_size.total_num_acl_packets,
                );
                ready_info = Some((version, bd_addr));
                return Ok(true);
            }
            Ok(false)
        },
    )?;

    let (version, bd_addr) = ready_info.ok_or(("ready", "controller ready info missing"))?;

    let write_inq_opcode = hci::opcode(hci::ogf::CONTROLLER_BASEBAND, WRITE_INQUIRY_MODE_OCF);
    host.send_command(Command::Raw {
        opcode: write_inq_opcode,
        params: vec![INQUIRY_MODE_RSSI_EIR],
    })
    .map_err(|_| ("inquiry-mode", "failed to queue Write_Inquiry_Mode"))?;

    drive_until(
        uart,
        &mut host,
        &mut keys,
        start,
        "inquiry-mode",
        Duration::from_secs(3),
        |ev| {
            if let HostEvent::HciEvent(Event::CommandComplete {
                opcode,
                return_params,
                ..
            }) = ev
                && opcode == write_inq_opcode
            {
                let status = return_params.first().copied().unwrap_or(0xff);
                if status == hci::status::SUCCESS {
                    info!("apple-bt: [stage=inquiry-mode] Write_Inquiry_Mode (RSSI+EIR) enabled");
                } else {
                    warn!(
                        "apple-bt: [stage=inquiry-mode] Write_Inquiry_Mode returned status={:#04x}; continuing",
                        status
                    );
                }
                return Ok(true);
            }
            Ok(false)
        },
    )?;

    info!("apple-bt: [stage=inquiry] starting 10 s inquiry");
    host.start_inquiry(INQUIRY_LENGTH_10S, 0)
        .map_err(|_| ("inquiry", "failed to queue Inquiry"))?;

    let mut peers = Vec::new();
    drive_until(
        uart,
        &mut host,
        &mut keys,
        start,
        "inquiry",
        Duration::from_secs(15),
        |ev| match ev {
            HostEvent::InquiryResult(dev) => {
                record_peer(&mut peers, dev);
                Ok(false)
            }
            HostEvent::InquiryComplete { status } => {
                info!(
                    "apple-bt: [stage=inquiry] complete status={:#04x} devices={}",
                    status,
                    peers.len()
                );
                Ok(true)
            }
            _ => Ok(false),
        },
    )?;

    for peer in &mut peers {
        if peer.name.is_some() {
            continue;
        }
        if host
            .request_remote_name(peer.bd_addr, peer.page_scan_repetition_mode, peer.clock_offset)
            .is_err()
        {
            continue;
        }
        let target = peer.bd_addr;
        let _ = drive_until(
            uart,
            &mut host,
            &mut keys,
            start,
            "remote-name",
            Duration::from_secs(3),
            |ev| {
                if let HostEvent::RemoteNameComplete {
                    status,
                    bd_addr,
                    name,
                } = ev
                    && bd_addr == target
                {
                    if status == hci::status::SUCCESS {
                        let resolved = String::from_utf8_lossy(&name).into_owned();
                        info!(
                            "apple-bt: [stage=remote-name] {} name={:?}",
                            bd_addr, resolved
                        );
                        peer.name = Some(resolved);
                    } else {
                        warn!(
                            "apple-bt: [stage=remote-name] {} status={:#04x}",
                            bd_addr, status
                        );
                    }
                    return Ok(true);
                }
                Ok(false)
            },
        );
    }

    Ok(ScanSummary {
        version,
        bd_addr,
        peers,
    })
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn bt_h4_host_path() {
        use alloc::collections::VecDeque;
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicBool, Ordering};

        use crate::sync::{Event as SyncEvent, SpinLock};

        assert_eq!(
            hcd::select_hcd_filename("MUR"),
            Ok("BCM.apple,n61-MUR.hcd")
        );
        assert_eq!(
            hcd::select_hcd_filename("tdk"),
            Ok("BCM.apple,n61-TDK.hcd")
        );
        assert_eq!(
            hcd::select_hcd_filename("USI"),
            Ok("BCM.apple,n61-USI.hcd")
        );
        assert!(hcd::select_hcd_filename("BAD").is_err());
        assert_eq!(power(8, false, true), Err("d2186_gpio: missing controller"));
        assert_eq!(power(8, false, false), Err("d2186_gpio: missing controller"));

        const UCON: usize = 0x04;
        const UTRSTAT: usize = 0x10;
        const UFSTAT: usize = 0x18;
        const UTXH: usize = 0x20;
        const URXH: usize = 0x24;
        const UBRDIV: usize = 0x28;
        const UFRACVAL: usize = 0x2C;

        const UCON_TXTHRESH_ENA: u32 = 1 << 13;
        const UTRSTAT_RXDR: u32 = 1 << 0;
        const UTRSTAT_TXFE: u32 = 1 << 1;
        const UTRSTAT_TXE: u32 = 1 << 2;
        const UTRSTAT_RXTHRESH: u32 = 1 << 4;
        const UTRSTAT_TXTHRESH: u32 = 1 << 5;
        const UTRSTAT_RXTO: u32 = 1 << 9;
        const UTRSTAT_W1C: u32 = UTRSTAT_RXTHRESH | UTRSTAT_TXTHRESH | (1 << 6) | UTRSTAT_RXTO;
        const UFSTAT_RX_FULL: u32 = 1 << 8;

        struct FakeHw {
            regs: [u32; 12],
            tx_wire: VecDeque<u8>,
            rx_fifo: VecDeque<u8>,
        }

        struct FakeBtUartIo {
            hw: SpinLock<FakeHw>,
            tx_ready: SyncEvent,
        }

        impl FakeBtUartIo {
            fn new() -> Self {
                Self {
                    hw: SpinLock::new(FakeHw {
                        regs: [0; 12],
                        tx_wire: VecDeque::new(),
                        rx_fifo: VecDeque::new(),
                    }),
                    tx_ready: SyncEvent::new(),
                }
            }
        }

        impl UartIo for Arc<FakeBtUartIo> {
            fn read32(&self, off: usize) -> u32 {
                let mut hw = self.hw.lock();
                match off {
                    UFSTAT => {
                        let rx_len = hw.rx_fifo.len();
                        if rx_len >= 16 {
                            UFSTAT_RX_FULL
                        } else {
                            (rx_len as u32) & 0x0f
                        }
                    }
                    URXH => u32::from(hw.rx_fifo.pop_front().unwrap_or(0)),
                    UTRSTAT => {
                        let mut v = hw.regs[UTRSTAT / 4] | UTRSTAT_TXFE | UTRSTAT_TXE;
                        if !hw.rx_fifo.is_empty() {
                            v |= UTRSTAT_RXDR;
                        }
                        v
                    }
                    _ => hw.regs[off / 4],
                }
            }

            fn write32(&self, off: usize, val: u32) {
                let notify = {
                    let mut hw = self.hw.lock();
                    match off {
                        UTXH => {
                            hw.tx_wire.push_back((val & 0xff) as u8);
                            true
                        }
                        UTRSTAT => {
                            hw.regs[UTRSTAT / 4] &= !(val & UTRSTAT_W1C);
                            false
                        }
                        UCON => {
                            hw.regs[UCON / 4] = val;
                            val & UCON_TXTHRESH_ENA != 0
                        }
                        _ => {
                            hw.regs[off / 4] = val;
                            false
                        }
                    }
                };
                if notify {
                    self.tx_ready.set();
                }
            }
        }

        let hw = Arc::new(FakeBtUartIo::new());
        let uart = Arc::new(S5lUartDriver::new(hw.clone(), 24_000_000, None));
        uart.init_hw(115_200, true).expect("init_hw");

        // Build a minimal 2-record .hcd image: Write_RAM (0xFC4C) + Launch_RAM (0xFC4E).
        let mut hcd_img = Vec::new();
        hcd_img.extend_from_slice(&hcd::vendor_op::WRITE_RAM.to_le_bytes());
        hcd_img.push(8);
        hcd_img.extend_from_slice(&0x2000_1000u32.to_le_bytes());
        hcd_img.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        hcd_img.extend_from_slice(&hcd::vendor_op::LAUNCH_RAM.to_le_bytes());
        hcd_img.push(4);
        hcd_img.extend_from_slice(&0x2000_1000u32.to_le_bytes());

        let stop = Arc::new(AtomicBool::new(false));
        let baud_checked = Arc::new(AtomicBool::new(false));

        let ctrl_hw = hw.clone();
        let ctrl_uart = uart.clone();
        let ctrl_stop = stop.clone();
        let ctrl_baud_checked = baud_checked.clone();

        let ctrl = sched::spawn("bt-fake-ctrl", move || {
            let mut rx_accum = Vec::new();
            let mut baud_switched = false;
            let mut write_ram_seen = false;
            let mut launch_ram_seen = false;

            let push_rx_chunked = |uart: &S5lUartDriver<Arc<FakeBtUartIo>>,
                                   hw: &FakeBtUartIo,
                                   pkt: &[u8]| {
                for chunk in pkt.chunks(16) {
                    {
                        let mut g = hw.hw.lock();
                        g.rx_fifo.extend(chunk);
                        g.regs[UTRSTAT / 4] |= UTRSTAT_RXTHRESH | UTRSTAT_RXTO;
                    }
                    uart.on_irq();
                }
            };

            let cmd_complete = |op: u16, ret: &[u8]| -> Vec<u8> {
                let mut pkt = Vec::with_capacity(6 + ret.len());
                pkt.push(0x04); // H4 Event
                pkt.push(hci::evt::COMMAND_COMPLETE);
                pkt.push((3 + ret.len()) as u8);
                pkt.push(1); // Num_HCI_Command_Packets
                pkt.extend_from_slice(&op.to_le_bytes());
                pkt.extend_from_slice(ret);
                pkt
            };

            let cmd_status = |op: u16, status: u8| -> Vec<u8> {
                let mut pkt = Vec::with_capacity(7);
                pkt.push(0x04);
                pkt.push(hci::evt::COMMAND_STATUS);
                pkt.push(4);
                pkt.push(status);
                pkt.push(1);
                pkt.extend_from_slice(&op.to_le_bytes());
                pkt
            };

            while !ctrl_stop.load(Ordering::Acquire) {
                let (drained, need_tx_irq, ubrdiv, ufracval) = {
                    let mut g = ctrl_hw.hw.lock();
                    let need_tx_irq = (g.regs[UCON / 4] & UCON_TXTHRESH_ENA) != 0;
                    let drained: Vec<u8> = g.tx_wire.drain(..).collect();
                    let ubrdiv = g.regs[UBRDIV / 4];
                    let ufracval = g.regs[UFRACVAL / 4];
                    (drained, need_tx_irq, ubrdiv, ufracval)
                };
                if need_tx_irq {
                    ctrl_uart.on_irq();
                }
                if drained.is_empty() {
                    ctrl_hw.tx_ready.reset();
                    let empty = { ctrl_hw.hw.lock().tx_wire.is_empty() };
                    if empty && !ctrl_stop.load(Ordering::Acquire) {
                        ctrl_hw.tx_ready.wait_timeout(Duration::from_millis(20));
                    }
                    continue;
                }
                rx_accum.extend_from_slice(&drained);

                while rx_accum.len() >= 4 {
                    assert_eq!(rx_accum[0], 0x01);
                    let plen = rx_accum[3] as usize;
                    if rx_accum.len() < 4 + plen {
                        break;
                    }
                    let op = u16::from_le_bytes([rx_accum[1], rx_accum[2]]);
                    let params = rx_accum[4..4 + plen].to_vec();
                    rx_accum.drain(..4 + plen);

                    if baud_switched {
                        assert_eq!((ubrdiv, ufracval), (0, 10));
                        if op == hci::op::READ_LOCAL_VERSION {
                            ctrl_baud_checked.store(true, Ordering::Release);
                        }
                    } else {
                        assert_eq!((ubrdiv, ufracval), (12, 0));
                    }

                    match op {
                        hci::op::RESET => {
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hcd::vendor_op::DOWNLOAD_MINIDRIVER => {
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hcd::vendor_op::WRITE_RAM => {
                            write_ram_seen = true;
                            assert_eq!(params, &[0x00, 0x10, 0x00, 0x20, 0xde, 0xad, 0xbe, 0xef]);
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hcd::vendor_op::LAUNCH_RAM => {
                            launch_ram_seen = true;
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hcd::vendor_op::UPDATE_BAUDRATE => {
                            assert_eq!(params[..2], [0x00, 0x00]);
                            assert_eq!(
                                u32::from_le_bytes([params[2], params[3], params[4], params[5]]),
                                TARGET_BT_BAUD
                            );
                            baud_switched = true;
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hci::op::READ_LOCAL_VERSION => {
                            let mut ret = vec![0x00, 0x07];
                            ret.extend_from_slice(&0x1234u16.to_le_bytes());
                            ret.push(0x07);
                            ret.extend_from_slice(&0x000fu16.to_le_bytes());
                            ret.extend_from_slice(&0x4345u16.to_le_bytes());
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &ret));
                        }
                        hci::op::READ_BD_ADDR => {
                            let addr = BdAddr::from_be_bytes([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
                            let mut ret = vec![0x00];
                            ret.extend_from_slice(&addr.to_le_bytes());
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &ret));
                        }
                        hci::op::READ_BUFFER_SIZE => {
                            let mut ret = vec![0x00];
                            ret.extend_from_slice(&1021u16.to_le_bytes());
                            ret.push(64);
                            ret.extend_from_slice(&8u16.to_le_bytes());
                            ret.extend_from_slice(&1u16.to_le_bytes());
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &ret));
                        }
                        hci::op::SET_EVENT_MASK
                        | hci::op::WRITE_SIMPLE_PAIRING_MODE => {
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        op if op == hci::opcode(hci::ogf::CONTROLLER_BASEBAND, WRITE_INQUIRY_MODE_OCF) => {
                            assert_eq!(params, &[INQUIRY_MODE_RSSI_EIR]);
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_complete(op, &[0x00]));
                        }
                        hci::op::INQUIRY => {
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_status(op, 0x00));

                            // Peer 1: Extended Inquiry Result with EIR Complete Local Name.
                            let p1 = BdAddr::from_be_bytes([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]);
                            let mut eir_evt = vec![0x04, hci::evt::EXTENDED_INQUIRY_RESULT, 255, 1];
                            eir_evt.extend_from_slice(&p1.to_le_bytes());
                            eir_evt.push(1); // page_scan_repetition_mode
                            eir_evt.push(0); // reserved
                            eir_evt.extend_from_slice(&[0x04, 0x04, 0x24]); // CoD
                            eir_evt.extend_from_slice(&0x1234u16.to_le_bytes());
                            eir_evt.push((-52i8) as u8);
                            let mut eir = [0u8; 240];
                            let name = b"Fake Headset";
                            eir[0] = (1 + name.len()) as u8;
                            eir[1] = 0x09;
                            eir[2..2 + name.len()].copy_from_slice(name);
                            eir_evt.extend_from_slice(&eir);
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &eir_evt);

                            // Peer 2: Inquiry Result with RSSI (no EIR name -> RemoteNameRequest).
                            let p2 = BdAddr::from_be_bytes([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x02]);
                            let mut rssi_evt = vec![0x04, hci::evt::INQUIRY_RESULT_WITH_RSSI, 15, 1];
                            rssi_evt.extend_from_slice(&p2.to_le_bytes());
                            rssi_evt.push(2); // PSRM
                            rssi_evt.push(0); // reserved
                            rssi_evt.extend_from_slice(&[0x40, 0x05, 0x00]); // CoD
                            rssi_evt.extend_from_slice(&0x0042u16.to_le_bytes());
                            rssi_evt.push((-65i8) as u8);
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &rssi_evt);

                            let inq_done = [0x04, hci::evt::INQUIRY_COMPLETE, 1, 0x00];
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &inq_done);
                        }
                        hci::op::REMOTE_NAME_REQUEST => {
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &cmd_status(op, 0x00));
                            let mut rn = vec![0x04, hci::evt::REMOTE_NAME_REQUEST_COMPLETE, 255, 0x00];
                            rn.extend_from_slice(&params[..6]);
                            let mut name_buf = [0u8; 248];
                            let rname = b"Fake Keyboard";
                            name_buf[..rname.len()].copy_from_slice(rname);
                            rn.extend_from_slice(&name_buf);
                            push_rx_chunked(&ctrl_uart, &ctrl_hw, &rn);
                        }
                        other => panic!("unexpected HCI opcode {other:#06x}"),
                    }
                }
            }
            assert!(write_ram_seen);
            assert!(launch_ram_seen);
        })
        .expect("spawn bt-fake-ctrl");

        let summary = run_bt_session(&*uart, &hcd_img).expect("run_bt_session");
        stop.store(true, Ordering::Release);
        hw.tx_ready.set();
        ctrl.join();
        uart.shutdown();

        assert!(baud_checked.load(Ordering::Acquire));
        assert_eq!(summary.version.company_id, 0x000f);
        assert_eq!(summary.version.lmp_subversion, 0x4345);
        assert_eq!(
            summary.bd_addr,
            BdAddr::from_be_bytes([0x11, 0x22, 0x33, 0x44, 0x55, 0x66])
        );
        assert_eq!(summary.peers.len(), 2);
        assert_eq!(summary.peers[0].name.as_deref(), Some("Fake Headset"));
        assert_eq!(summary.peers[0].rssi, Some(-52));
        assert_eq!(summary.peers[1].name.as_deref(), Some("Fake Keyboard"));
        assert_eq!(summary.peers[1].rssi, Some(-65));
    }
);
