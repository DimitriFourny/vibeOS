//! Early BCM4345 FullMAC firmware boot over the T7000 PCIe BAR windows.
//!
//! This stops before DMA/msgbuf operation. PCI bus mastering stays disabled because the DART
//! translation tables are a later phase.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use crate::drivers::apple::{d2186_gpio, pcie};
use crate::mm::mmio::MmioRegion;
use crate::{bootargs, dtb, fs, info, mm, sched, warn};
use vibe_brcm::Error;
use vibe_brcm::chip::{self, Backplane, BringUp, BringUpStep, TcmWriter};
use vibe_brcm::shared::{CONSOLE_INFO_MIN_LEN, ConsoleInfo, SHARED_HEADER_MIN_LEN, SharedInfo};

const BAR0_WINDOW: usize = 0x80;
const BAR0_APERTURE: usize = 0x1000;
const BAR0_WINDOW_SIZE: u32 = 0x1000;
const BAR0_MIN_SIZE: usize = BAR0_APERTURE + BAR0_WINDOW_SIZE as usize;
const FW_PREFIX: &str = "brcmfmac4345-pcie.apple,tempranillo";
const FW_FILE: &str = "brcmfmac4345-pcie.apple,tempranillo.bin";
const BRINGUP_TIMEOUT_MS: u32 = 5000;
const CONSOLE_SECONDS: usize = 10;
const CONSOLE_LINE_MAX: usize = 240;

static POWERED: AtomicBool = AtomicBool::new(false);

pub fn requested() -> bool {
    bootargs::value("wifi") == Some("on")
}

/// Runs before PCIe training so REG_ON is sequenced ahead of link bring-up.
pub fn prepare() -> bool {
    if !requested() {
        return false;
    }
    if bootargs::value("pcie") == Some("off") {
        warn!("brcmfmac: wifi=on conflicts with pcie=off; not powering the endpoint");
        return false;
    }
    if let Err(error) = d2186_gpio::set_wlan_vdd(true) {
        reset_after_failure(&format!("REG_ON failed: {:?}", error));
        return false;
    }
    let Some(delay_us) = wlan_settle_delay_us() else {
        reset_after_failure("wlan regulator has no DT off-on-delay-us");
        return false;
    };
    sched::sleep(Duration::from_micros(u64::from(delay_us)));
    info!(
        "brcmfmac: REG_ON=1; regulator settle delay {} us complete",
        delay_us
    );
    if !pcie::set_wifi_perst(false) {
        reset_after_failure("could not deassert DT-described PERST");
        return false;
    }
    POWERED.store(true, Ordering::Release);
    true
}

/// Starts the bounded firmware and console work without holding up the boot path.
pub fn init_late() {
    if !requested() {
        return;
    }
    if !POWERED.load(Ordering::Acquire) {
        warn!("brcmfmac: not starting; REG_ON preparation did not complete");
        return;
    }
    match sched::spawn("apple-brcmfmac", brcmfmac_thread) {
        Ok(_) => info!("brcmfmac: firmware worker started"),
        Err(_) => fail("could not start Wi-Fi firmware thread"),
    }
}

fn wlan_settle_delay_us() -> Option<u32> {
    let fdt = dtb::get();
    let wifi = fdt.find_compatible("pci14e4,43ab").next()?;
    let regulator = fdt.find_phandle(wifi.prop_u32("vdd-supply")?)?;
    regulator.prop_u32("off-on-delay-us")
}

/// Runs chip enumeration, the bounded BringUp state machine and the fixed 10-second console sample.
fn brcmfmac_thread() {
    let Some(dev) = pcie::wifi_device() else {
        fail("PCIe enumeration produced no Wi-Fi device");
        return;
    };
    if dev.vendor_id != 0x14e4 || dev.device_id != 0x43ab {
        fail("unexpected PCI identity");
        return;
    }
    if dev.bar0_size < BAR0_MIN_SIZE as u64 || dev.bar2_size == 0 {
        fail("PCI BAR sizing returned an unusable aperture");
        return;
    }
    let Ok(bar0) = mm::ioremap(dev.bar0 as usize, dev.bar0_size as usize) else {
        fail("BAR0 mapping failed");
        return;
    };
    let Ok(bar2) = mm::ioremap(dev.bar2 as usize, dev.bar2_size as usize) else {
        fail("BAR2 mapping failed");
        return;
    };
    let Some(firmware) = read_file(&format!("/lib/firmware/brcm/{FW_FILE}")) else {
        fail("firmware file missing or unreadable");
        return;
    };
    let Some(nvram_name) = select_nvram() else {
        fail("no usable n61 NVRAM file");
        return;
    };
    let Some(nvram_text) = read_file(&format!("/lib/firmware/brcm/{nvram_name}")) else {
        fail("selected NVRAM file missing or unreadable");
        return;
    };
    let Ok(nvram) = vibe_brcm::nvram::parse_nvram(&nvram_text) else {
        fail("NVRAM parse failed");
        return;
    };

    let mut bp = BackplaneWindow::new(MmioIo::new(bar0));
    let mut tcm = TcmWindow::new(MmioIo::new(bar2));
    let chip = match chip::enumerate_chip(&mut bp) {
        Ok(c) => c,
        Err(e) => {
            fail_error("chip enumeration", e);
            return;
        }
    };
    let Some(cr4) = chip.find_core(chip::CORE_ARM_CR4) else {
        fail("ARM CR4 core absent");
        return;
    };
    let ram_size = match chip::cr4_ram_size(&mut bp, cr4.core_base) {
        Ok(n) => n,
        Err(e) => {
            fail_error("TCM sizing", e);
            return;
        }
    };
    info!(
        "brcmfmac: chip id={:#06x} rev={} RAM base={:#x} size={:#x} fw bytes={} nvram bytes={} ({})",
        chip.chip_id,
        chip.chip_rev,
        chip::BCM4345_CR4_RAM_BASE,
        ram_size,
        firmware.len(),
        nvram.bytes.len(),
        nvram_name
    );

    let mut boot = BringUp::new(&firmware, &nvram.bytes, None, BRINGUP_TIMEOUT_MS);
    let mut elapsed_ms = 0;
    let (shared_addr, ram_base, ram_size) = loop {
        match boot.step(&mut bp, &mut tcm, elapsed_ms) {
            Ok(BringUpStep::PollAfterMs(ms)) => {
                info!(
                    "brcmfmac: CR4 released; shared pointer not ready, polling after {} ms",
                    ms
                );
                // `vibe-brcm` accumulates the elapsed sleep from each prior poll itself.
                elapsed_ms = ms;
                sched::sleep(Duration::from_millis(u64::from(ms)));
            }
            Ok(BringUpStep::Ready {
                shared_addr,
                ram_base,
                ram_size,
            }) => {
                break (shared_addr, ram_base, ram_size);
            }
            Err(e) => {
                fail_error("firmware bring-up", e);
                return;
            }
        }
    };
    let mut shared_bytes = vec![0; SHARED_HEADER_MIN_LEN];
    if let Err(e) = tcm.read_tcm(shared_addr, &mut shared_bytes) {
        fail_error("shared-area read", e);
        return;
    }
    let shared = match SharedInfo::parse(&shared_bytes, ram_base, ram_size) {
        Ok(v) => v,
        Err(e) => {
            fail_error("shared-area parse", e);
            return;
        }
    };
    info!(
        "brcmfmac: shared @{:#x} version={}",
        shared_addr, shared.version
    );
    poll_console(&mut tcm, shared.console_addr, ram_base, ram_size);
}

fn fail(reason: &str) {
    reset_after_failure(reason);
}

fn fail_error(context: &str, error: Error) {
    reset_after_failure(&format!("{context}: {:?}", error));
}

fn reset_after_failure(reason: &str) {
    warn!("brcmfmac: {reason}; asserting PERST and requesting REG_ON=0");
    if !pcie::set_wifi_perst(true) {
        warn!("brcmfmac: could not assert DT-described PERST during cleanup");
    }
    if let Err(error) = d2186_gpio::set_wlan_vdd(false) {
        warn!(
            "brcmfmac: could not drive REG_ON low during cleanup: {:?}",
            error
        );
    }
    POWERED.store(false, Ordering::Release);
}

fn read_file(path: &str) -> Option<Vec<u8>> {
    let (file, _) = fs::ops::open(path, vibe_abi::fs::READ).ok()?;
    let size = usize::try_from(file.stat().ok()?.size).ok()?;
    if size == 0 || size > 8 * 1024 * 1024 {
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
    Some(bytes)
}

fn select_nvram() -> Option<String> {
    let mut names = fs::ops::list("/lib/firmware/brcm").ok()?;
    names.retain(|name| name.starts_with(&format!("{FW_PREFIX}-")) && name.ends_with(".txt"));
    names.sort();
    if let Some(requested) = bootargs::value("brcmnvram") {
        if requested.contains('/')
            || requested.contains('\\')
            || !names.iter().any(|n| n == requested)
        {
            warn!(
                "brcmfmac: brcmnvram={} is not an installed board file",
                requested
            );
            return None;
        }
        return Some(requested.to_string());
    }
    let fallback = names.into_iter().find(|name| name.contains("-m-"))?;
    warn!(
        "brcmfmac: OTP module identity unavailable; using first -m- NVRAM file {}",
        fallback
    );
    Some(fallback)
}

fn poll_console(tcm: &mut impl TcmWriter, console_addr: u32, ram_base: u32, ram_size: u32) {
    if console_addr == 0 {
        return;
    }
    let mut header = vec![0; CONSOLE_INFO_MIN_LEN];
    if tcm.read_tcm(console_addr, &mut header).is_err() {
        return;
    }
    let Ok(info) = ConsoleInfo::parse(&header, ram_base, ram_size) else {
        return;
    };
    let mut cursor = info.write_idx;
    let mut line = Vec::with_capacity(CONSOLE_LINE_MAX);
    for _ in 0..CONSOLE_SECONDS {
        sched::sleep(Duration::from_secs(1));
        if tcm.read_tcm(console_addr, &mut header).is_err() {
            break;
        }
        let Ok(next) = ConsoleInfo::parse(&header, ram_base, ram_size) else {
            break;
        };
        let count = if next.write_idx >= cursor {
            next.write_idx - cursor
        } else {
            next.buf_size - cursor + next.write_idx
        };
        if count > 0 {
            let first = count.min(next.buf_size - cursor);
            let mut bytes = vec![0; first as usize];
            if tcm.read_tcm(next.buf_addr + cursor, &mut bytes).is_ok() {
                emit_console(&bytes, &mut line);
            }
            let rest = count - first;
            if rest > 0 {
                let mut bytes = vec![0; rest as usize];
                if tcm.read_tcm(next.buf_addr, &mut bytes).is_ok() {
                    emit_console(&bytes, &mut line);
                }
            }
        }
        cursor = next.write_idx;
    }
    if !line.is_empty() {
        log_console_line(&line);
    }
}

fn emit_console(bytes: &[u8], line: &mut Vec<u8>) {
    for &b in bytes {
        if b == b'\n' {
            log_console_line(line);
            line.clear();
        } else if b != b'\r' && line.len() < CONSOLE_LINE_MAX {
            line.push(b);
        }
    }
}

fn log_console_line(line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    info!("brcmfmac fw: {}", text);
}

trait BarIo {
    fn len(&self) -> usize;
    fn read8(&mut self, offset: usize) -> Option<u8>;
    fn write8(&mut self, offset: usize, value: u8) -> bool;
    fn read32(&mut self, offset: usize) -> Option<u32>;
    fn write32(&mut self, offset: usize, value: u32) -> bool;
}

struct MmioIo(MmioRegion);

impl MmioIo {
    fn new(regs: MmioRegion) -> Self {
        Self(regs)
    }
}

impl BarIo for MmioIo {
    fn len(&self) -> usize {
        self.0.len()
    }
    fn read8(&mut self, offset: usize) -> Option<u8> {
        (offset < self.len()).then(|| self.0.read8(offset))
    }
    fn write8(&mut self, offset: usize, value: u8) -> bool {
        if offset >= self.len() {
            return false;
        }
        self.0.write8(offset, value);
        true
    }
    fn read32(&mut self, offset: usize) -> Option<u32> {
        (offset.checked_add(4)? <= self.len() && offset.is_multiple_of(4))
            .then(|| self.0.read32(offset))
    }
    fn write32(&mut self, offset: usize, value: u32) -> bool {
        if offset.checked_add(4).is_none_or(|e| e > self.len()) || !offset.is_multiple_of(4) {
            return false;
        }
        self.0.write32(offset, value);
        true
    }
}

struct BackplaneWindow<I> {
    io: I,
}

impl<I: BarIo> BackplaneWindow<I> {
    fn new(io: I) -> Self {
        Self { io }
    }
}

impl<I: BarIo> Backplane for BackplaneWindow<I> {
    fn read32(&mut self, addr: u32) -> u32 {
        if !addr.is_multiple_of(4) || BAR0_MIN_SIZE > self.io.len() {
            return 0;
        }
        let window = addr & !(BAR0_WINDOW_SIZE - 1);
        if !self.io.write32(BAR0_WINDOW, window) {
            return 0;
        }
        self.io
            .read32(BAR0_APERTURE + (addr as usize & (BAR0_WINDOW_SIZE as usize - 1)))
            .unwrap_or(0)
    }
    fn write32(&mut self, addr: u32, value: u32) {
        if !addr.is_multiple_of(4) || BAR0_MIN_SIZE > self.io.len() {
            return;
        }
        let window = addr & !(BAR0_WINDOW_SIZE - 1);
        if self.io.write32(BAR0_WINDOW, window) {
            self.io.write32(
                BAR0_APERTURE + (addr as usize & (BAR0_WINDOW_SIZE as usize - 1)),
                value,
            );
        }
    }
}

struct TcmWindow<I> {
    io: I,
}

impl<I: BarIo> TcmWindow<I> {
    fn new(io: I) -> Self {
        Self { io }
    }
}

impl<I: BarIo> TcmWriter for TcmWindow<I> {
    fn write_tcm(&mut self, addr: u32, data: &[u8]) -> Result<(), Error> {
        let start = addr as usize;
        if start
            .checked_add(data.len())
            .is_none_or(|end| end > self.io.len())
        {
            return Err(Error::OutOfBounds);
        }
        for (i, &b) in data.iter().enumerate() {
            if !self.io.write8(start + i, b) {
                return Err(Error::OutOfBounds);
            }
        }
        Ok(())
    }
    fn read_tcm(&mut self, addr: u32, out: &mut [u8]) -> Result<(), Error> {
        let start = addr as usize;
        if start
            .checked_add(out.len())
            .is_none_or(|end| end > self.io.len())
        {
            return Err(Error::OutOfBounds);
        }
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.io.read8(start + i).ok_or(Error::OutOfBounds)?;
        }
        Ok(())
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn brcmfmac_bar_windows_boot_fake_chip() {
        use alloc::collections::BTreeMap;
        use alloc::rc::Rc;
        use core::cell::RefCell;

        const RAM_BASE: u32 = chip::BCM4345_CR4_RAM_BASE;
        const RAM_SIZE: usize = 0x000c_8000;
        const EROM: u32 = 0x1810_0000;
        const CR4: u32 = 0x1800_2000;
        const WRAP: u32 = 0x1810_2000;
        struct FakeChip {
            regs: BTreeMap<u32, u32>,
            tcm: Vec<u8>,
            released: bool,
            polls: u8,
        }
        let mut regs = BTreeMap::new();
        regs.insert(
            chip::SI_ENUM_BASE + chip::CC_CHIPID,
            (1 << 28) | (6 << 16) | u32::from(chip::CHIP_ID_BCM4345),
        );
        regs.insert(chip::SI_ENUM_BASE + chip::CC_EROMPTR, EROM);
        let mut words = Vec::new();
        let mut core = |id: u16, base: u32, wrap: Option<u32>| {
            words.extend([1 | (u32::from(id) << 8), 1 | (7 << 24), 1 | 4 | base]);
            if let Some(w) = wrap {
                words.push(1 | 4 | 0x80 | w);
            }
        };
        core(chip::CORE_CC, 0x1800_0000, None);
        core(chip::CORE_ARM_CR4, CR4, Some(WRAP));
        core(chip::CORE_PCIE2, 0x1800_3000, Some(0x1810_3000));
        words.push(0xf);
        for (i, v) in words.into_iter().enumerate() {
            regs.insert(EROM + (i as u32) * 4, v);
        }
        regs.insert(CR4 + chip::ARMCR4_CAP, 4);
        regs.insert(CR4 + chip::ARMCR4_BANKINFO, 24);
        let chip = Rc::new(RefCell::new(FakeChip {
            regs,
            tcm: vec![0; 0x300000],
            released: false,
            polls: 0,
        }));
        struct FakeBar0(Rc<RefCell<FakeChip>>, u32);
        impl BarIo for FakeBar0 {
            fn len(&self) -> usize {
                BAR0_MIN_SIZE
            }
            fn read8(&mut self, _: usize) -> Option<u8> {
                None
            }
            fn write8(&mut self, _: usize, _: u8) -> bool {
                false
            }
            fn read32(&mut self, o: usize) -> Option<u32> {
                let c = self.0.borrow();
                if o == BAR0_WINDOW {
                    Some(self.1)
                } else if (BAR0_APERTURE..BAR0_MIN_SIZE).contains(&o) {
                    Some(
                        *c.regs
                            .get(&(self.1 + (o - BAR0_APERTURE) as u32))
                            .unwrap_or(&0),
                    )
                } else {
                    None
                }
            }
            fn write32(&mut self, o: usize, v: u32) -> bool {
                if o == BAR0_WINDOW {
                    self.1 = v;
                    return true;
                }
                if (BAR0_APERTURE..BAR0_MIN_SIZE).contains(&o) {
                    let mut c = self.0.borrow_mut();
                    let a = self.1 + (o - BAR0_APERTURE) as u32;
                    c.regs.insert(a, v);
                    if a == WRAP + chip::AI_IOCTRL && v & chip::SICF_CPUHALT == 0 {
                        c.released = true;
                    }
                    return true;
                }
                false
            }
        }
        struct FakeBar2(Rc<RefCell<FakeChip>>);
        impl BarIo for FakeBar2 {
            fn len(&self) -> usize {
                0x300000
            }
            fn read8(&mut self, o: usize) -> Option<u8> {
                let mut c = self.0.borrow_mut();
                let ptr = RAM_BASE as usize + RAM_SIZE - 4;
                if (ptr..ptr + 4).contains(&o) && c.released {
                    if o == ptr {
                        c.polls = c.polls.saturating_add(1);
                    }
                    let value = if c.polls > 0 { RAM_BASE + 0x1000 } else { 0 };
                    return value.to_le_bytes().get(o - ptr).copied();
                }
                c.tcm.get(o).copied()
            }
            fn write8(&mut self, o: usize, v: u8) -> bool {
                if let Some(slot) = self.0.borrow_mut().tcm.get_mut(o) {
                    *slot = v;
                    true
                } else {
                    false
                }
            }
            fn read32(&mut self, o: usize) -> Option<u32> {
                let c = self.0.borrow();
                let b = c.tcm.get(o..o + 4)?;
                Some(u32::from_le_bytes(b.try_into().ok()?))
            }
            fn write32(&mut self, o: usize, v: u32) -> bool {
                self.0.borrow_mut().tcm.get_mut(o..o + 4).is_some_and(|b| {
                    b.copy_from_slice(&v.to_le_bytes());
                    true
                })
            }
        }
        let mut bp = BackplaneWindow::new(FakeBar0(chip.clone(), 0));
        let mut tcm = TcmWindow::new(FakeBar2(chip.clone()));
        let fw = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let nvram = vibe_brcm::nvram::parse_nvram(b"boardtype=0x76\n").unwrap();
        let mut boot = BringUp::new(&fw, &nvram.bytes, None, 1000);
        assert!(matches!(
            boot.step(&mut bp, &mut tcm, 0).unwrap(),
            BringUpStep::PollAfterMs(_)
        ));
        let ready = boot.step(&mut bp, &mut tcm, 10).unwrap();
        let (shared, base, size) = match ready {
            BringUpStep::Ready {
                shared_addr,
                ram_base,
                ram_size,
            } => (shared_addr, ram_base, ram_size),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(base, RAM_BASE);
        assert_eq!(size, RAM_SIZE as u32);
        assert_eq!(shared, RAM_BASE + 0x1000);
        let mut header = [0u8; SHARED_HEADER_MIN_LEN];
        let mut f = chip.borrow_mut();
        f.tcm[shared as usize..shared as usize + 4].copy_from_slice(&6u32.to_le_bytes());
        f.tcm[shared as usize + 48..shared as usize + 52]
            .copy_from_slice(&(RAM_BASE + 0x2000).to_le_bytes());
        drop(f);
        tcm.read_tcm(shared, &mut header).unwrap();
        assert_eq!(SharedInfo::parse(&header, base, size).unwrap().version, 6);
        assert_eq!(
            &chip.borrow().tcm[RAM_BASE as usize..RAM_BASE as usize + fw.len()],
            &fw
        );
    }
);
