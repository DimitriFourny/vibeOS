// Ported from OrchardLinux sound/soc/apple/s8000-mca.c (Copyright (C) 2026 Berkay Kosebay;
// GPL-2.0-only OR MIT), used under the MIT terms. Only the T7001 path is kept: MCA version 1
// (`apple,t7001-mca`, `t7001_mca_hw`, `mca_v1_regs`), TX only, and the i2s-switch route.

//! iPad Air 2 (`j81`) speaker bring-up, phases N3 + N4: MCA3 I2S/TDM transmitter, the I2S
//! switch route, the NCO bit clock, and a test-tone playback loop over SmartIO DMA.
//!
//! Nothing here runs unless the SmartIO coprocessor is up (`sio=` boot flag) AND the boot
//! argument `audiotest` is present. Arguments:
//!
//! - `audiotest[=HZ]`   play a sine tone (default 440 Hz, clamped to 100..=4000)
//! - `audioms=MS`       tone length (default 3000, at most 30000)
//! - `audioamp=left|right|both` also power the speaker amplifier(s); without it the amplifiers
//!   are never touched, so the stream goes nowhere audible
//! - `audiogain=N`      amplifier gain, default 4, capped at `max98721::GAIN_MAX`
//!
//! Stream: 48 kHz, TDM of 8 slots x 16 bit in a 256-bit frame (a 12.288 MHz bit clock from NCO
//! channel 3 at 24.576 MHz, SCLK = NCO / 2), MCA3 as clock provider. Only slots 0 and 1 carry
//! data (`TX_SLOTS` = 0x3), so the DMA stream is plain 2-channel S16LE; the other six slots are
//! driven as zero by the hardware. Known-good values on a running J81 under Linux: TX_CFG 0x109,
//! FRAME 0x0f107007.

use alloc::vec::Vec;
use core::time::Duration;

use super::max98721::{self, Amp, Side};
use super::nco::Nco;
use super::sio::{self, DmaConfig, Sio};
use crate::arch::cpu::dcache_clean_poc;
use crate::bootargs;
use crate::drivers::virtio::dma::DmaBuf;
use crate::dtb::{self, Node};
use crate::mm::{self, mmio::MmioRegion};
use crate::{info, sched, time, warn};

// ---- MCA version 1 registers (`MCA_V1_*` of the Linux table) ----
//
// DANGER: reading MCA v1 offset 0x64 resets the SoC (observed on hardware). The only offsets this
// driver may read or write are the ones the C v1 table names, so every access goes through
// `Reg`, which has no other values. Do not add a register that is not in that table.
#[derive(Clone, Copy)]
#[repr(usize)]
enum Reg {
    Version = 0x00,
    FifoSize = 0x04,
    Sample = 0x08,
    Frame = 0x0c,
    IrqEn = 0x10,
    Pad = 0x14,
    TxCfg = 0x18,
    TxCtl = 0x1c,
    TxFifoCfg = 0x20,
    TxSlots = 0x24,
    RxCfg = 0x2c,
    RxCtl = 0x30,
    RxFifoCfg = 0x34,
    RxSlots = 0x38,
    IrqStatus = 0x40,
    Reset = 0x44,
    Flush = 0x48,
}

const FRAME_MASTER: u32 = 1 << 0;
const FRAME_RUN: u32 = 1 << 1;
const FRAME_POL: u32 = 1 << 2;
const CFG_EN: u32 = 1 << 0;
const RESET_TX: u32 = 1 << 0;
const RESET_RX: u32 = 1 << 1;
/// FIFO errors of both directions / frame error enables (`MCA_V1_IRQ_EN_*`).
const IRQ_EN_FIFO: u32 = 1 << 0;
const IRQ_EN_FRAME: u32 = 1 << 1;
/// Latched whether enabled or not; write 1 to clear.
const IRQ_TX_UNDERFLOW: u32 = 1 << 12;
const IRQ_TX_OVERFLOW: u32 = 1 << 13;
const IRQ_RX_UNDERFLOW: u32 = 1 << 28;
const IRQ_RX_OVERFLOW: u32 = 1 << 29;
const IRQ_FRAME_ERROR: u32 = 1 << 31;
const IRQ_CAUSES: u32 =
    IRQ_TX_UNDERFLOW | IRQ_TX_OVERFLOW | IRQ_RX_UNDERFLOW | IRQ_RX_OVERFLOW | IRQ_FRAME_ERROR;

// ---- The J81 MCA3 speaker link (`t7001_mca_hw`, ADT iisConfig) ----
const RATE: u32 = 48_000;
const SLOT_BITS: u32 = 16;
const SLOTS: u32 = 8;
const FRAME_BITS: u32 = 256;
const SYNC_BITS: u32 = 16;
const CHANNELS: u32 = 2;
/// Version 1 runs the NCO at twice SCLK (`nco_per_sclk`).
const BITCLK_HZ: u32 = RATE * FRAME_BITS * 2;
const WIDTH_CODE: u32 = 1; // 16-bit slots
const FRAME_CFG: u32 =
    (SYNC_BITS - 1) << 24 | WIDTH_CODE << 20 | (SLOTS - 1) << 12 | FRAME_POL | FRAME_MASTER; // 0x0f107005
const SAMPLE_CFG: u32 = (32 - 16) << 8 | (32 - 16);
const PAD_CFG: u32 = FRAME_BITS - SLOT_BITS * SLOTS;
const TX_CFG: u32 = 0x109;
const RX_CFG: u32 = 0x00b;
const TX_SLOTS: u32 = 0x3;
const RX_SLOTS: u32 = 0xff;
const RX_FIFO_CFG: u32 = 0x0003_0004;
/// `MCA_V1_XX_CTL_IOS`: written by iOS on T7001, meaning unknown.
const XX_CTL: u32 = 0xd;
const VERSION_V1: u32 = 1;

const POLL_NS: u64 = 10_000_000;

// ---- I2S switch v3 (`i2s-switch,s5l8960x`): pinN at 4N, audN at 4(5+N), OE at 4(15+N) ----
const SW_NODES: u32 = 5;
const SW_CODE_NONE: u32 = 0x18;
const SW_NODE_DEFAULT: u32 = 0x0018_1818;
const SW_OE_CLK: u32 = 1 << 0;
const SW_OE_DATA: u32 = 1 << 4;

// ---- Playback ----
const PERIOD_FRAMES: usize = 960; // 20 ms
const PERIOD_BYTES: usize = PERIOD_FRAMES * CHANNELS as usize * 2;
const PERIODS: usize = 8;
const FADE_FRAMES: u64 = 480;
/// -20 dBFS (3277 / 32768), then the /4 the Linux driver applies to every sample on this board
/// (no speaker protection yet): the wire level is -32 dBFS, the level heard on a J81.
const TONE_PEAK: i32 = 3277 / 4;
const DEFAULT_HZ: u32 = 440;
const DEFAULT_MS: u64 = 3000;
const DEFAULT_GAIN: u8 = 4;
const LOG_EVERY_NS: u64 = 500_000_000;
const DRAIN_NS: u64 = 500_000_000;

struct Regs(MmioRegion);

impl Regs {
    fn rd(&self, r: Reg) -> u32 {
        self.0.read32(r as usize)
    }

    fn wr(&self, r: Reg, v: u32) {
        self.0.write32(r as usize, v);
    }

    /// Polls until `reg & mask == 0` (bounded busy wait, a few microseconds in practice).
    fn wait_clear(&self, r: Reg, mask: u32) -> bool {
        let deadline = time::now_ns() + POLL_NS;
        while self.rd(r) & mask != 0 {
            if time::now_ns() >= deadline {
                return false;
            }
            core::hint::spin_loop();
        }
        true
    }
}

/// Everything the device tree gave: where the blocks are and how they are wired.
struct Wiring {
    mca: Regs,
    switch: MmioRegion,
    nco: Nco,
    nco_channel: usize,
    sw_aud: u32,
    sw_pin: u32,
    endpoint: u8,
}

fn cell(node: &Node<'_>, prop: &str, idx: usize) -> Option<u32> {
    let b = node.prop(prop)?.get(idx * 4..idx * 4 + 4)?;
    Some(u32::from_be_bytes(b.try_into().ok()?))
}

fn map_node(node: &Node<'_>, what: &str) -> Option<MmioRegion> {
    let (pa, len) = node.reg().next()?;
    match mm::ioremap(pa as usize, len as usize) {
        Ok(r) => Some(r),
        Err(_) => {
            warn!("apple-mca: ioremap of {} at {:#x} failed", what, pa);
            None
        }
    }
}

impl Wiring {
    /// Reads the MCA3 node and what it points to, powers the blocks and maps them.
    fn from_dt() -> Option<Wiring> {
        let fdt = dtb::get();
        let node = fdt.find_compatible("apple,t7001-mca").find(|n| {
            n.prop_str("status")
                .is_none_or(|s| s == "okay" || s == "ok")
        })?;
        // clocks = <&nco CHANNEL>, dmas = <&sio ENDPOINT>, apple,i2s-switch = <&sw AUD PIN>
        let nco_node = fdt.find_phandle(cell(&node, "clocks", 0)?)?;
        let nco_channel = cell(&node, "clocks", 1)? as usize;
        let names = node.prop_strs("dma-names").collect::<alloc::vec::Vec<_>>();
        let tx_index = names.iter().position(|name| name.contains("tx"))?;
        let endpoint = cell(&node, "dmas", tx_index * 2 + 1)? as u8;
        let sw_node = fdt.find_phandle(cell(&node, "apple,i2s-switch", 0)?)?;
        let (sw_aud, sw_pin) = (
            cell(&node, "apple,i2s-switch", 1)?,
            cell(&node, "apple,i2s-switch", 2)?,
        );
        if !nco_node.is_compatible("apple,t7001-nco")
            || !sw_node.is_compatible("apple,t7001-i2s-switch")
            || sw_aud >= SW_NODES
            || sw_pin >= SW_NODES
        {
            warn!("apple-mca: unexpected MCA3 wiring in the device tree");
            return None;
        }

        for n in [&node, &nco_node, &sw_node] {
            if let Err(e) = super::pmgr::power_on(n) {
                warn!("apple-mca: power-on failed: {:?}", e);
                return None;
            }
        }
        let mca = map_node(&node, "mca")?;
        let switch = map_node(&sw_node, "i2s-switch")?;
        let nco = Nco::from_node(&nco_node)?;
        Some(Wiring {
            mca: Regs(mca),
            switch,
            nco,
            nco_channel,
            sw_aud,
            sw_pin,
            endpoint,
        })
    }
}

/// `mca_tx_depth` (AppleAE2MCA::_getFIFODepth, TX direction).
fn tx_depth(fifo_tx: u32) -> u32 {
    let per_ms = (RATE * CHANNELS / 2000).next_multiple_of(4);
    let min = (CHANNELS * 2 + 3) & 0x3fc;
    let depth = if per_ms < min {
        min
    } else {
        per_ms.min(fifo_tx - 3)
    };
    (depth & !3).max(4)
}

impl Wiring {
    fn sw_pin_reg(&self) -> usize {
        4 * self.sw_pin as usize
    }

    fn sw_aud_reg(&self) -> usize {
        4 * (5 + self.sw_aud as usize)
    }

    fn sw_oe_reg(&self) -> usize {
        4 * (15 + self.sw_pin as usize)
    }

    /// `mca_route`: the pin takes data and the clock from the MCA (provider) and drives both;
    /// the MCA takes data from the pin and no clock. Off: the reset values.
    fn route(&self, on: bool) {
        let (mut pin, mut aud, mut oe) = (SW_NODE_DEFAULT, SW_NODE_DEFAULT, 0);
        if on {
            let a = self.sw_aud;
            let p = 8 + self.sw_pin;
            pin = a | a << 8 | a << 16;
            aud = SW_CODE_NONE | p << 8 | p << 16;
            oe = SW_OE_DATA | SW_OE_CLK;
        }
        self.switch.write32(self.sw_pin_reg(), pin);
        self.switch.write32(self.sw_aud_reg(), aud);
        self.switch.write32(self.sw_oe_reg(), oe);
    }

    /// The first-direction `prepare` of the Linux driver: bit clock, block reset and
    /// configuration, error interrupts latched (the IRQ line itself is not used), frame
    /// programmed but not running, route on.
    fn prepare(&self) -> Result<(), &'static str> {
        let m = &self.mca;
        let version = m.rd(Reg::Version) >> 16;
        let fifo = m.rd(Reg::FifoSize) & 0x3ff;
        info!("apple-mca: version {:#x}, TX FIFO {:#x}", version, fifo);
        if version != VERSION_V1 {
            return Err("not an MCA version 1 block");
        }
        let fifo = if fifo < 8 { 0x40 } else { fifo };
        let depth = tx_depth(fifo);

        let p = self
            .nco
            .set_rate(self.nco_channel, BITCLK_HZ)
            .map_err(|_| "NCO rate not reachable")?;
        info!(
            "apple-mca: NCO {} -> {} Hz: div {:#x} inc1 {:#x} inc2 {:#x}",
            self.nco.parent_hz(),
            BITCLK_HZ,
            p.div,
            p.inc1,
            p.inc2
        );
        self.nco.enable(self.nco_channel);

        // mca_init_block (v1: waits for the flush only, not for the reset).
        m.wr(Reg::Reset, RESET_TX | RESET_RX);
        m.wr(Reg::Flush, 1);
        if !m.wait_clear(Reg::Flush, 1) {
            return Err("flush timed out");
        }
        m.wr(Reg::IrqEn, 0);
        m.wr(Reg::IrqStatus, IRQ_CAUSES);
        m.wr(Reg::TxCtl, XX_CTL);
        m.wr(Reg::RxCtl, XX_CTL);
        m.wr(Reg::Sample, SAMPLE_CFG);
        m.wr(Reg::TxFifoCfg, depth | (depth - 1) << 16);
        m.wr(Reg::RxFifoCfg, RX_FIFO_CFG);
        m.wr(Reg::Pad, PAD_CFG);
        m.wr(Reg::TxSlots, TX_SLOTS);
        m.wr(Reg::RxSlots, RX_SLOTS);
        m.wr(Reg::TxCfg, TX_CFG & !CFG_EN);
        m.wr(Reg::RxCfg, RX_CFG & !CFG_EN);

        m.wr(Reg::IrqEn, IRQ_EN_FIFO | IRQ_EN_FRAME);
        m.wr(Reg::Frame, FRAME_CFG);
        self.route(true);
        Ok(())
    }

    /// `mca_trigger` start: clear stale causes, enable TX, run the frame (clocks start).
    fn start_tx(&self) {
        let m = &self.mca;
        m.wr(Reg::IrqStatus, IRQ_CAUSES);
        m.wr(Reg::TxCfg, TX_CFG | CFG_EN);
        m.wr(Reg::Frame, FRAME_CFG | FRAME_RUN);
    }

    /// `mca_trigger` stop: TX off and reset; a provider keeps the frame until `release`.
    fn stop_tx(&self) {
        let m = &self.mca;
        m.wr(Reg::TxCfg, 0);
        // Version 1 RESET_TX is sticky until Flush; prepare() waits for that flush instead.
        m.wr(Reg::Reset, RESET_TX);
    }

    /// `mca_hw_free` (last stream): interrupts masked, frame stopped, route and bit clock off.
    fn release(&self) {
        self.mca.wr(Reg::IrqEn, 0);
        self.mca.wr(Reg::Frame, 0);
        self.route(false);
        self.nco.disable(self.nco_channel);
    }
}

/// Q15 sine of a phase where a full circle is 2^32: the parabolic approximation with the
/// usual 0.225 correction (about 0.1 % distortion), integer only (no FP in the kernel).
fn sin_q15(phase: u32) -> i32 {
    let t = (phase as i32 >> 16) as i64; // -32768..=32767 = -1.0..1.0 over a circle
    let y = (4 * t * (32768 - t.abs())) >> 15;
    let r = y + ((7373 * (((y * y.abs()) >> 15) - y)) >> 15);
    r.clamp(-32768, 32767) as i32
}

/// A sine with a short fade in and out, produced period by period.
struct Tone {
    phase: u32,
    step: u32,
    pos: u64,
    total: u64,
}

impl Tone {
    fn new(hz: u32, ms: u64) -> Tone {
        Tone {
            phase: 0,
            step: (((hz as u64) << 32) / RATE as u64) as u32,
            pos: 0,
            total: ms * RATE as u64 / 1000,
        }
    }

    fn done(&self) -> bool {
        self.pos >= self.total
    }

    /// Writes one period (stereo, the same sample in both channels) at `off` of `buf`; frames
    /// past the end of the tone are silence.
    fn fill(&mut self, buf: &DmaBuf, off: usize) {
        for i in 0..PERIOD_FRAMES {
            let sample = if self.pos < self.total {
                let edge = self.pos.min(self.total - 1 - self.pos).min(FADE_FRAMES) as i32;
                let amp = TONE_PEAK * edge / FADE_FRAMES as i32;
                let s = (sin_q15(self.phase) * amp) >> 15;
                self.phase = self.phase.wrapping_add(self.step);
                self.pos += 1;
                s as i16
            } else {
                0
            };
            let v = sample as u16;
            buf.write::<u16>(off + i * 4, v);
            buf.write::<u16>(off + i * 4 + 2, v);
        }
        dcache_clean_poc(buf.va(off), PERIOD_BYTES);
    }
}

/// Owns the running hardware: whatever happens, dropping it leaves the amplifiers, the SmartIO
/// endpoint, MCA3 and the NCO off.
struct Stream {
    hw: Wiring,
    sio: &'static Sio,
    amps: Vec<Amp>,
    prepared: bool,
    queued: bool,
    running: bool,
    ring: Option<DmaBuf>,
}

impl Stream {
    /// Amplifiers first (global enable off first), then the DMA endpoint, then MCA3.
    fn finish(&mut self) {
        for amp in self.amps.iter_mut() {
            amp.disable();
        }
        if self.queued {
            if let Err(e) = self.sio.stop(self.hw.endpoint) {
                warn!("apple-mca: SmartIO stop failed: {:?}", e);
            }
            let deadline = time::now_ns() + DRAIN_NS;
            // The ring must not go back to the allocator while the IOP may still DMA from it:
            // wait until every submitted transfer on the endpoint has completed (bounded).
            while time::now_ns() < deadline {
                while self.sio.poll_complete(self.hw.endpoint).is_some() {}
                if !self.sio.busy(self.hw.endpoint) {
                    break;
                }
                sched::sleep(Duration::from_millis(1));
            }
            self.queued = false;
        }
        if self.running {
            self.hw.stop_tx();
            self.running = false;
        }
        if self.prepared {
            self.hw.release();
            self.prepared = false;
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.finish();
    }
}

struct Options {
    hz: u32,
    ms: u64,
    amps: Vec<Side>,
    gain: u8,
}

fn parse_options() -> Option<Options> {
    let hz = bootargs::value("audiotest")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_HZ)
        .clamp(100, 4000);
    let ms = bootargs::value("audioms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MS)
        .clamp(100, 30_000);
    let amps = match bootargs::value("audioamp") {
        None => Vec::new(),
        Some("left") => alloc::vec![Side::Left],
        Some("right") => alloc::vec![Side::Right],
        Some("both") => alloc::vec![Side::Left, Side::Right],
        Some(other) => {
            warn!(
                "apple-mca: audioamp={} is not left|right|both, not starting",
                other
            );
            return None;
        }
    };
    let gain = bootargs::value("audiogain")
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(DEFAULT_GAIN)
        .min(max98721::GAIN_MAX);
    Some(Options { hz, ms, amps, gain })
}

fn log_progress(s: &Stream, t0: u64, periods: u64, bytes: u64) {
    let m = &s.hw.mca;
    let raw = m.rd(Reg::IrqStatus);
    // Acknowledge what was read so the next line shows new events only.
    m.wr(Reg::IrqStatus, raw & IRQ_CAUSES);
    info!(
        "apple-mca: t={} ms periods={} bytes={} irq={:#x}{} tx_cfg={:#x} frame={:#x} sio_errors={}",
        (time::now_ns() - t0) / 1_000_000,
        periods,
        bytes,
        raw,
        if raw & (IRQ_TX_UNDERFLOW | IRQ_TX_OVERFLOW) != 0 {
            " (TX FIFO ERROR)"
        } else {
            ""
        },
        m.rd(Reg::TxCfg),
        m.rd(Reg::Frame),
        s.sio.errors()
    );
}

/// The thread body: bring everything up, play, tear everything down.
fn play(hw: Wiring, sio: &'static Sio, opts: Options) {
    // Amplifiers are initialised first, outputs off; any failure aborts before a stream exists.
    let mut amps = Vec::new();
    for side in &opts.amps {
        match Amp::init(*side, opts.gain) {
            Some(a) => amps.push(a),
            None => {
                warn!("apple-mca: amplifier {} not usable, aborting", side.name());
                return;
            }
        }
    }
    let ep = hw.endpoint;
    let mut s = Stream {
        hw,
        sio,
        amps,
        prepared: false,
        queued: false,
        running: false,
        ring: None,
    };

    let Some(ring) = DmaBuf::new(PERIODS * PERIOD_BYTES) else {
        warn!("apple-mca: cannot allocate the DMA ring");
        return;
    };
    s.ring = Some(ring);
    let ring = s.ring.as_ref().expect("just assigned");
    let mut tone = Tone::new(opts.hz, opts.ms);
    for i in 0..PERIODS {
        tone.fill(&ring, i * PERIOD_BYTES);
    }

    if let Err(why) = s.hw.prepare() {
        warn!("apple-mca: MCA3 setup failed: {}", why);
        return;
    }
    s.prepared = true;
    let cfg = DmaConfig::mca_tx(2, RATE, CHANNELS);
    if let Err(e) = sio.configure(ep, &cfg) {
        warn!("apple-mca: SmartIO configure failed: {:?}", e);
        return;
    }
    // slot_of[tag] = ring period the tag's transfer reads.
    let mut slot_of = [usize::MAX; 32];
    let mut inflight = 0usize;
    for i in 0..PERIODS {
        s.queued = true;
        match sio.submit(ep, ring.pa(i * PERIOD_BYTES).as_u64(), PERIOD_BYTES) {
            Ok(tag) => {
                slot_of[tag as usize & 31] = i;
                inflight += 1;
            }
            Err(e) => {
                warn!("apple-mca: SmartIO submit failed: {:?}", e);
                return;
            }
        }
    }

    let errors_at_start = sio.errors();
    s.hw.start_tx();
    s.running = true;
    for amp in s.amps.iter_mut() {
        info!(
            "apple-mca: enabling {} amplifier, gain {}",
            amp.side().name(),
            amp.gain()
        );
        if !amp.enable() {
            warn!("apple-mca: amplifier enable failed, aborting");
            return;
        }
    }
    info!(
        "apple-mca: streaming {} Hz for {} ms, {} amplifier(s)",
        opts.hz,
        opts.ms,
        s.amps.len()
    );

    let t0 = time::now_ns();
    // Safety net: the tone plus its buffered tail plus a second.
    let limit = t0 + (opts.ms + PERIODS as u64 * 20 + 1000) * 1_000_000;
    let (mut periods, mut bytes, mut next_log) = (0u64, 0u64, t0 + LOG_EVERY_NS);
    let mut failed = false;
    while !(tone.done() && inflight == 0) {
        if time::now_ns() >= limit {
            warn!("apple-mca: playback did not finish in time");
            failed = true;
            break;
        }
        if sio.errors() != errors_at_start {
            warn!("apple-mca: SmartIO reported a transfer error, stopping");
            failed = true;
            break;
        }
        match sio.poll_complete(ep) {
            Some((tag, n)) => {
                periods += 1;
                bytes += n as u64;
                inflight -= 1;
                let slot = slot_of[tag as usize & 31];
                if slot == usize::MAX || tone.done() {
                    continue;
                }
                tone.fill(&ring, slot * PERIOD_BYTES);
                match sio.submit(ep, ring.pa(slot * PERIOD_BYTES).as_u64(), PERIOD_BYTES) {
                    Ok(t) => {
                        slot_of[t as usize & 31] = slot;
                        inflight += 1;
                    }
                    Err(e) => {
                        warn!("apple-mca: SmartIO resubmit failed: {:?}", e);
                        failed = true;
                        break;
                    }
                }
            }
            None => sched::sleep(Duration::from_millis(1)),
        }
        if time::now_ns() >= next_log {
            log_progress(&s, t0, periods, bytes);
            next_log += LOG_EVERY_NS;
        }
    }
    log_progress(&s, t0, periods, bytes);

    // Stop: amplifiers, then the endpoint (queued commands complete), then MCA3.
    for amp in s.amps.iter_mut() {
        amp.disable();
    }
    if let Err(e) = sio.stop(ep) {
        warn!("apple-mca: SmartIO stop failed: {:?}", e);
    }
    s.queued = false;
    let drain_until = time::now_ns() + DRAIN_NS;
    while inflight > 0 && time::now_ns() < drain_until {
        match sio.poll_complete(ep) {
            Some(_) => inflight -= 1,
            None => sched::sleep(Duration::from_millis(1)),
        }
    }
    s.finish();
    info!(
        "apple-mca: done{}: {} periods, {} bytes, {} left in flight",
        if failed { " (with errors)" } else { "" },
        periods,
        bytes,
        inflight
    );
}

/// Starts the test tone if SmartIO runs and `audiotest` is on the command line; otherwise does
/// nothing. Call after `sio::init`.
pub fn init() {
    if !bootargs::has("audiotest") {
        return;
    }
    let Some(sio) = sio::get() else {
        warn!("apple-mca: audiotest needs SmartIO (boot with sio and its firmware)");
        return;
    };
    let Some(opts) = parse_options() else { return };
    let Some(hw) = Wiring::from_dt() else {
        warn!("apple-mca: no usable apple,t7001-mca wiring in the device tree");
        return;
    };
    info!(
        "apple-mca: MCA3 endpoint {:#x}, NCO channel {}, switch aud{} -> pin{}",
        hw.endpoint, hw.nco_channel, hw.sw_aud, hw.sw_pin
    );
    if let Err(e) = sched::spawn("apple-audio", move || play(hw, sio, opts)) {
        warn!("apple-mca: cannot start the playback thread: {:?}", e);
    }
}
