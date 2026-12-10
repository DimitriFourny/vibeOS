//! Silent, opt-in PIO tone path for the iPhone 6 A8 MCA2 speaker pins.
//!
//! Hardware facts are re-expressed from linux-on-iphone6 kernel patches. Patch 0012 adds
//! `sound/soc/apple/mca-t7000.c` with SPDX `GPL-2.0-only` (patch line 57); only facts are used:
//! MCA/shim offsets (lines 86-125), 48 kHz/8x16 clocking (lines 153-159), and setup/route order
//! (lines 246-305). The DT resource and channel-2 facts are from patch 0013, lines 34-58. No
//! GPL-only source code is copied. The current Orchard DT exposes a narrower MCA and switch
//! resource set than the patch DT, so optional shim-wrapper setup is performed only when DT names
//! that resource.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use super::{nco::Nco, pinctrl, pmgr};
use crate::dtb::{self, IrqSpec, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Once, SpinLock};
use crate::{bootargs, info, irq, sched, time, warn};

#[path = "mca_t7000_math.rs"]
mod math;
use math::{FRAME_MASTER, FRAME_WORDS, SAMPLE_RATE, TONE_FRAMES, TONE_HZ, phase_step, sine_q15};

const TONE_SECONDS: u64 = math::TONE_SECONDS;
const FIFO_BYTES: u32 = 0xcc;
const FIFO_WORDS: u32 = FIFO_BYTES / 4;
const FIFO_COUNT_MASK: u32 = 0x1ff;
const SAMPLE_PEAK: i32 = 1024;
const IRQ_STATUS_ALL: u32 = 0xb000_3000;
const IRQ_TX_UNDERFLOW: u32 = 1 << 12;
const IRQ_TX_OVERFLOW: u32 = 1 << 13;
const IRQ_TX_FIFO_LEVEL: u32 = 1 << 15;
const SHIM_TX: usize = 0x1000;
const SHIM_TX_PORT: usize = 0x2000;
const SHIM_XFER: usize = 0x00;
const SHIM_TIMEOUT: usize = 0x04;
const SHIM_WINDOW: usize = 0x08;
const SHIM_TRIGGER: usize = 0x0c;
const SHIM_ENABLE: usize = 0x10;
const SHIM_LINK: usize = 0x14;
const SHIM_COUNT: usize = 0x18;
const WRAP_SHIM_OFF_TX: usize = 0x1008;
const WRAP_SHIM_ON_TX: usize = 0x1010;
const WRAP_DATA_MASK_TX: usize = 0x1000;
const WRAP_TIMEOUT_MASK_TX: usize = 0x1080;
const WRAP_UNAVAIL_MASK_TX: usize = 0x1040;
const WRAP_SWITCH_PIN_BASE: usize = 0x3000;
const WRAP_SWITCH_PINCTL_BASE: usize = 0x303c;
const WRAP_MCLK_BASE: usize = 0x2000;
const SWITCH_WRAP_OFFSET: u64 = 0x3000;
const WRAP_LEN: usize = 0x4000;
const MCA_CMD: usize = 0x44;
const MCA_RESET: usize = 0x48;
const RESET_GO: u32 = 1;
const MCA_FRAME_CFG: usize = 0x0c;
const MCA_IRQ_EN: usize = 0x10;
const MCA_TX_CTL: usize = 0x18;
const MCA_TX_UNK1C: usize = 0x1c;
const MCA_TX_FIFO: usize = 0x20;
const MCA_TX_MASK: usize = 0x24;
const MCA_IRQ_STATUS: usize = 0x40;
const MCA_FIFO_PAD: usize = 0x08;
const MCA_PAD_BITS: usize = 0x14;
const FRAME_RUN: u32 = 1 << 1;
const FRAME_POL: u32 = 1 << 2;
const FRAME_CFG_8X16: u32 = math::FRAME_CFG_8X16;
const MCA_TX_CTL_IDLE: u32 = 0x208;
const TDM_SAMPLE_CFG: u32 = 0x0017_0018;
const RESET_GPIO_COMPAT: &str = "apple,t7000-pinctrl";

struct McaVariant {
    compatible: &'static str,
    index: u32,
    nco_channel: usize,
    frame_cfg: u32,
}

// Patch 0012's `mca2` uses NCO channel 2; the Orchard S5L8960X TDM compatible names that same
// A8 speaker block. Keeping the mapping keyed by compatible avoids borrowing the iPad MCA3 path.
const MCA_VARIANTS: &[McaVariant] = &[
    McaVariant {
        compatible: "apple,t7000-mca",
        index: 2,
        nco_channel: 2,
        frame_cfg: FRAME_CFG_8X16,
    },
    McaVariant {
        compatible: "apple,s5l8960x-mca-tdm",
        index: 2,
        nco_channel: 2,
        frame_cfg: FRAME_CFG_8X16,
    },
];

struct Tone {
    phase: u32,
    step: u32,
    frame: u64,
    word_in_frame: u8,
    fifo_port_word: u8,
}

impl Tone {
    fn new() -> Self {
        Self {
            phase: 0,
            step: phase_step(TONE_HZ, SAMPLE_RATE),
            frame: 0,
            word_in_frame: 0,
            fifo_port_word: 0,
        }
    }

    fn next_word(&mut self) -> (usize, u32, bool) {
        let sample = if self.frame < TONE_FRAMES && self.word_in_frame == 0 {
            let value = ((sine_q15(self.phase) * SAMPLE_PEAK) >> 15) as i16;
            self.phase = self.phase.wrapping_add(self.step);
            value as u16 as u32
        } else {
            0
        };
        let offset = SHIM_TX_PORT + usize::from(self.fifo_port_word) * 4;
        self.fifo_port_word = (self.fifo_port_word + 1) % 8;
        self.word_in_frame += 1;
        let frame_done = self.word_in_frame == FRAME_WORDS;
        if frame_done {
            self.word_in_frame = 0;
            self.frame = self.frame.saturating_add(1);
        }
        (offset, sample, frame_done)
    }
}

struct AudioState {
    mca: MmioRegion,
    wrap: MmioRegion,
    shim_index: u32,
    tone: SpinLock<Tone>,
    frames_sent: AtomicU64,
    irq_count: AtomicU64,
    underruns: AtomicU64,
    stopped: AtomicBool,
    irq: IrqSpec,
}

static AUDIO: Once<AudioState> = Once::new();

/// Runs only for the exact `audiotest=tone` opt-in; disabled DT nodes are intentionally probed.
pub fn init() {
    if bootargs::value("audiotest") != Some("tone") {
        return;
    }
    let fdt = dtb::get();
    let Some((node, variant)) = select_mca(fdt) else {
        info!("apple-mca-t7000: audiotest=tone requested; no A8 MCA node in this DTB");
        return;
    };
    let disabled = node
        .prop_str("status")
        .is_some_and(|s| s != "okay" && s != "ok");
    info!(
        "apple-mca-t7000: audiotest=tone; probing {} (status={}, opt-in ignores disabled)",
        node.name(),
        node.prop_str("status").unwrap_or("okay")
    );
    if disabled {
        info!(
            "apple-mca-t7000: {} is disabled in DT; explicit test opt-in permits probing",
            node.name()
        );
    }
    let Some((amp_pin, amp_active_low)) = speaker_amp_reset(fdt) else {
        warn!("apple-mca-t7000: speaker amp reset GPIO missing; refusing the silent test");
        return;
    };
    // The phone-test brief explicitly requires GPIO 49 low; leave it asserted after the test.
    pinctrl::set_output(amp_pin, !amp_active_low);
    info!(
        "apple-mca-t7000: CS35L19 reset GPIO {} held low; codec untouched",
        amp_pin
    );
    if sched::spawn("apple-mca-t7000-tone", move || {
        run_test(node, variant, amp_pin)
    })
    .is_err()
    {
        warn!("apple-mca-t7000: could not start test thread");
    }
}

fn select_mca<'a>(fdt: &'a vibe_fdt::Fdt<'a>) -> Option<(Node<'a>, &'static McaVariant)> {
    let mut nodes = fdt.nodes().filter(|node| {
        MCA_VARIANTS
            .iter()
            .any(|variant| node.is_compatible(variant.compatible))
    });
    let node = nodes
        .find(|node| {
            node.prop_u32("power-domains")
                .and_then(|ph| fdt.find_phandle(ph))
                .and_then(|pd| pd.prop_str("label"))
                == Some("mca2")
        })
        .or_else(|| fdt.find_compatible("apple,s5l8960x-mca-tdm").next())
        .or_else(|| fdt.find_compatible("apple,t7000-mca").next())?;
    let variant = MCA_VARIANTS
        .iter()
        .find(|variant| node.is_compatible(variant.compatible))?;
    Some((node, variant))
}

fn speaker_amp_reset(fdt: &vibe_fdt::Fdt<'_>) -> Option<(u32, bool)> {
    let amp = fdt.find_compatible("cirrus,cs35l19").next()?;
    let prop = amp.prop("reset-gpios")?;
    let phandle = cell(prop, 0)?;
    let pin = cell(prop, 1)?;
    let flags = cell(prop, 2)?;
    let controller = fdt.find_phandle(phandle)?;
    if !controller.is_compatible(RESET_GPIO_COMPAT) && !controller.is_compatible("apple,pinctrl") {
        return None;
    }
    Some((pin, flags & 1 != 0))
}

fn run_test(node: Node<'static>, variant: &'static McaVariant, amp_pin: u32) {
    let Some((nco_node, nco_channel)) = find_nco(node, variant) else {
        warn!("apple-mca-t7000: no NCO clock reference in DT; test aborted");
        return;
    };
    let Some((mca_pa, mca_len)) = node.reg().next() else {
        warn!("apple-mca-t7000: {} has no MCA register range", node.name());
        return;
    };
    if mca_len < (SHIM_TX_PORT + 8 * 4) as u64 {
        warn!("apple-mca-t7000: MCA range is too short for its PIO FIFO aperture");
        return;
    }
    let Some((wrap_pa, wrap_len, switch_node)) = find_wrapper(node) else {
        warn!("apple-mca-t7000: wrapper/I2S-switch range missing; no hardware writes made");
        return;
    };
    if wrap_len < WRAP_LEN {
        warn!("apple-mca-t7000: wrapper range is too short");
        return;
    }
    if let Err(error) = pmgr::power_on(&nco_node) {
        warn!("apple-mca-t7000: NCO power domain failed: {:?}", error);
        return;
    }
    if let Err(error) = pmgr::power_on(&node) {
        warn!("apple-mca-t7000: MCA power domain failed: {:?}", error);
        return;
    }
    if let Err(error) = pmgr::power_on(&switch_node) {
        warn!(
            "apple-mca-t7000: I2S-switch power domain failed: {:?}",
            error
        );
        return;
    }
    let Ok(mca) = mm::ioremap(mca_pa as usize, mca_len as usize) else {
        warn!("apple-mca-t7000: MCA ioremap failed");
        return;
    };
    let Ok(wrap) = mm::ioremap(wrap_pa, wrap_len) else {
        warn!("apple-mca-t7000: audio wrapper ioremap failed");
        return;
    };
    let Some(nco) = Nco::from_node(&nco_node) else {
        warn!("apple-mca-t7000: NCO mapping or reference rate unavailable");
        return;
    };
    let programmed = match nco.set_rate(nco_channel, SAMPLE_RATE * 256) {
        Ok(value) => value,
        Err(error) => {
            warn!("apple-mca-t7000: NCO rate setup failed: {:?}", error);
            return;
        }
    };
    nco.enable(nco_channel);
    info!(
        "apple-mca-t7000: NCO parent={} Hz target={} Hz channel={} div={:#x} inc1={:#x} inc2={:#x} enabled={}",
        nco.parent_hz(),
        SAMPLE_RATE * 256,
        nco_channel,
        programmed.div,
        programmed.inc1,
        programmed.inc2,
        nco.is_enabled(nco_channel)
    );
    let (aud_index, pin_index) = switch_indices(node).unwrap_or((variant.index, variant.index));
    if let Err(reason) = prepare_mca(mca, wrap, aud_index, pin_index) {
        warn!("apple-mca-t7000: setup stopped at {}", reason);
        nco.disable(nco_channel);
        return;
    }
    let Some(irq) = node.interrupts().next() else {
        warn!("apple-mca-t7000: MCA FIFO interrupt missing from DT");
        shutdown_hardware(mca, wrap, aud_index, pin_index, nco_channel, &nco, None);
        return;
    };
    let state = AudioState {
        mca,
        wrap,
        shim_index: 1 << (13 + variant.index),
        tone: SpinLock::new(Tone::new()),
        frames_sent: AtomicU64::new(0),
        irq_count: AtomicU64::new(0),
        underruns: AtomicU64::new(0),
        stopped: AtomicBool::new(false),
        irq,
    };
    if AUDIO.set(state).is_err() {
        warn!("apple-mca-t7000: one-shot test state was already installed");
        shutdown_hardware(mca, wrap, aud_index, pin_index, nco_channel, &nco, None);
        return;
    }
    let Some(state) = AUDIO.get() else {
        warn!("apple-mca-t7000: test state publication failed");
        shutdown_hardware(mca, wrap, aud_index, pin_index, nco_channel, &nco, None);
        return;
    };
    if irq::register_spec(irq, mca_fifo_irq, 0).is_err() {
        warn!("apple-mca-t7000: MCA FIFO IRQ registration failed");
        shutdown_hardware(mca, wrap, aud_index, pin_index, nco_channel, &nco, None);
        return;
    }
    irq::set_name(irq.intid, "mca2-fifo");
    state.mca.write32(
        MCA_IRQ_EN,
        IRQ_TX_FIFO_LEVEL | IRQ_TX_UNDERFLOW | IRQ_TX_OVERFLOW,
    );
    let prefetched = fill_available(state);
    if prefetched == 0 {
        warn!("apple-mca-t7000: shim FIFO exposed no writable words");
        shutdown_hardware(
            mca,
            wrap,
            aud_index,
            pin_index,
            nco_channel,
            &nco,
            Some(state),
        );
        return;
    }
    state.mca.write32(SHIM_TX + SHIM_TRIGGER, FIFO_BYTES - 0x20);
    state.mca.write32(SHIM_TX + SHIM_LINK, 1);
    state.wrap.write32(WRAP_SHIM_ON_TX, state.shim_index);
    state.mca.write32(MCA_TX_CTL, MCA_TX_CTL_IDLE | 1);
    state
        .mca
        .write32(MCA_FRAME_CFG, variant.frame_cfg | FRAME_MASTER | FRAME_RUN);
    info!(
        "apple-mca-t7000: frame=48 kHz TDM 8x16 cfg={:#010x} irq={} prefill={} words; amp reset GPIO {} remains low",
        state.mca.read32(MCA_FRAME_CFG),
        irq.intid,
        prefetched,
        amp_pin
    );

    let started = time::now_ns();
    for second in 1..=TONE_SECONDS {
        sched::sleep(Duration::from_secs(1));
        let frames = state.frames_sent.load(Ordering::Relaxed);
        let underruns = state.underruns.load(Ordering::Relaxed);
        let level = state.mca.read32(SHIM_TX + SHIM_COUNT) & FIFO_COUNT_MASK;
        let elapsed = (time::now_ns().saturating_sub(started) / 1_000_000_000).min(second);
        info!(
            "apple-mca-t7000: t={}s frames sent={} underruns={} FIFO level={}/{} words irq={}",
            elapsed,
            frames,
            underruns,
            level,
            FIFO_WORDS,
            state.irq_count.load(Ordering::Relaxed)
        );
    }
    shutdown_hardware(
        mca,
        wrap,
        aud_index,
        pin_index,
        nco_channel,
        &nco,
        Some(state),
    );
    info!(
        "apple-mca-t7000: 10-second silent PIO test stopped; amp reset GPIO {} still low",
        amp_pin
    );
}

fn find_nco(node: Node<'static>, variant: &McaVariant) -> Option<(Node<'static>, usize)> {
    let fdt = dtb::get();
    if let Some(clocks) = node.prop("clocks") {
        let phandle = cell(clocks, 0)?;
        let channel = cell(clocks, 1).unwrap_or(variant.nco_channel as u32) as usize;
        if let Some(nco) = fdt.find_phandle(phandle) {
            return Some((nco, channel));
        }
    }
    let nco = fdt
        .find_compatible("apple,t7000-nco")
        .next()
        .or_else(|| fdt.find_compatible("apple,t7001-nco").next())
        .or_else(|| fdt.find_compatible("apple,nco").next())?;
    Some((nco, variant.nco_channel))
}

fn find_wrapper(node: Node<'static>) -> Option<(usize, usize, Node<'static>)> {
    let fdt = dtb::get();
    if let Some((pa, len)) = reg_named(node, "wrapper") {
        let switch = fdt
            .find_phandle(cell(node.prop("apple,i2s-switch")?, 0)?)
            .or_else(|| fdt.find_compatible("apple,t7001-i2s-switch").next())?;
        return Some((pa as usize, len as usize, switch));
    }
    let switch = node
        .prop("apple,i2s-switch")
        .and_then(|prop| cell(prop, 0))
        .and_then(|phandle| fdt.find_phandle(phandle))
        .or_else(|| fdt.find_compatible("apple,t7001-i2s-switch").next())
        .or_else(|| fdt.find_compatible("apple,s5l8960x-i2s-switch").next())?;
    let (switch_pa, _switch_len) = switch.reg().next()?;
    let anchor = if switch.is_compatible("apple,t7001-i2s-switch")
        || switch.is_compatible("apple,s5l8960x-i2s-switch")
    {
        SWITCH_WRAP_OFFSET
    } else {
        return None;
    };
    let wrap_pa = switch_pa.checked_sub(anchor)?;
    Some((wrap_pa as usize, WRAP_LEN, switch))
}

fn reg_named(node: Node<'static>, wanted: &str) -> Option<(u64, u64)> {
    let index = node
        .prop_strs("reg-names")
        .position(|name| name == wanted)?;
    node.reg().nth(index)
}

fn switch_indices(node: Node<'static>) -> Option<(u32, u32)> {
    let prop = node.prop("apple,i2s-switch")?;
    Some((cell(prop, 1)?, cell(prop, 2)?))
}

fn prepare_mca(
    mca: MmioRegion,
    wrap: MmioRegion,
    aud_index: u32,
    pin_index: u32,
) -> Result<(), &'static str> {
    // Register offsets and ordering are facts from patch 0012 lines 86-125 and 246-305.
    mca.write32(MCA_CMD, 3);
    mca.write32(MCA_RESET, RESET_GO);
    let deadline = time::now_ns().saturating_add(10_000_000);
    while mca.read32(MCA_RESET) & RESET_GO != 0 {
        if time::now_ns() >= deadline {
            return Err("MCA soft reset timeout");
        }
        sched::sleep(Duration::from_micros(50));
    }
    mca.write32(MCA_IRQ_EN, 0);
    mca.write32(MCA_TX_UNK1C, 0xd);
    mca.write32(MCA_TX_FIFO, TDM_SAMPLE_CFG);
    mca.write32(MCA_FIFO_PAD, 0x1010);
    mca.write32(MCA_PAD_BITS, 0);
    mca.write32(MCA_TX_MASK, 1);
    mca.write32(MCA_TX_CTL, MCA_TX_CTL_IDLE);
    wrap.write32(WRAP_DATA_MASK_TX, u32::MAX);
    wrap.write32(WRAP_TIMEOUT_MASK_TX, u32::MAX);
    wrap.write32(WRAP_UNAVAIL_MASK_TX, 0);
    wrap.write32(WRAP_SHIM_OFF_TX, 1 << (13 + aud_index));
    mca.write32(SHIM_TX + SHIM_LINK, 0);
    mca.write32(SHIM_TX + SHIM_ENABLE, 0);
    let _ = wrap.read32(0);
    let _ = wrap.read32(0);
    mca.write32(SHIM_TX + SHIM_XFER, 0x21);
    mca.write32(SHIM_TX + SHIM_WINDOW, FIFO_WORDS << 16);
    mca.write32(SHIM_TX + SHIM_TRIGGER, FIFO_BYTES - 0x20);
    mca.write32(SHIM_TX + SHIM_TIMEOUT, 0);
    mca.write32(SHIM_TX + SHIM_ENABLE, 1);
    wrap.write32(
        WRAP_SWITCH_PIN_BASE + 4 * pin_index as usize,
        0x0018_0000 | (aud_index << 8) | pin_index,
    );
    wrap.write32(WRAP_SWITCH_PINCTL_BASE + 4 * pin_index as usize, 0x11);
    wrap.write32(0x3000 + 4 * (5 + aud_index as usize), 0x0018_1818);
    let frame = FRAME_CFG_8X16 | FRAME_MASTER;
    mca.write32(MCA_FRAME_CFG, frame);
    if mca.read32(MCA_FRAME_CFG) != frame {
        return Err("frame register readback mismatch");
    }
    Ok(())
}

fn fill_available(state: &AudioState) -> u32 {
    let count = state.mca.read32(SHIM_TX + SHIM_COUNT) & FIFO_COUNT_MASK;
    let free = count.min(FIFO_WORDS);
    let mut tone = state.tone.lock();
    for _ in 0..free {
        let (offset, word, frame_done) = tone.next_word();
        state.mca.write32(offset, word);
        if frame_done {
            state.frames_sent.fetch_add(1, Ordering::Relaxed);
        }
    }
    let after = state.mca.read32(SHIM_TX + SHIM_COUNT) & FIFO_COUNT_MASK;
    let _ = after;
    free
}

fn mca_fifo_irq(_intid: u32, _ctx: usize) {
    let Some(state) = AUDIO.get() else { return };
    if state.stopped.load(Ordering::Relaxed) {
        return;
    }
    state.irq_count.fetch_add(1, Ordering::Relaxed);
    let status = state.mca.read32(MCA_IRQ_STATUS);
    if status & IRQ_TX_UNDERFLOW != 0 {
        state.underruns.fetch_add(1, Ordering::Relaxed);
    }
    state.mca.write32(MCA_IRQ_STATUS, status & IRQ_STATUS_ALL);
    fill_available(state);
}

fn shutdown_hardware(
    mca: MmioRegion,
    wrap: MmioRegion,
    aud_index: u32,
    pin_index: u32,
    nco_channel: usize,
    nco: &Nco,
    state: Option<&AudioState>,
) {
    if let Some(state) = state {
        state.stopped.store(true, Ordering::Release);
        irq::unregister(state.irq.intid);
    }
    mca.write32(MCA_IRQ_EN, 0);
    mca.write32(MCA_TX_CTL, MCA_TX_CTL_IDLE);
    mca.write32(SHIM_TX + SHIM_LINK, 0);
    mca.write32(SHIM_TX + SHIM_ENABLE, 0);
    wrap.write32(WRAP_SHIM_OFF_TX, 1 << (13 + aud_index));
    wrap.write32(WRAP_SWITCH_PINCTL_BASE + 4 * pin_index as usize, 0);
    wrap.write32(0x3000 + 4 * (5 + aud_index as usize), 0x0018_1818);
    mca.write32(MCA_FRAME_CFG, FRAME_CFG_8X16 | FRAME_MASTER);
    mca.write32(MCA_CMD, 1 << 8);
    nco.disable(nco_channel);
}

fn cell(bytes: &[u8], index: usize) -> Option<u32> {
    let start = index.checked_mul(4)?;
    Some(u32::from_be_bytes(
        bytes.get(start..start + 4)?.try_into().ok()?,
    ))
}

