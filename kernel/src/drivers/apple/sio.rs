// Ported from OrchardLinux drivers/soc/apple/apple-sio-core.c and drivers/dma/apple-sio-dma.c
// (Paul Praschl, Berkay Kösebay; GPL-2.0-only OR MIT), used under the MIT terms.

//! SmartIO (SIO) coprocessor driver for the A8X (`apple,t7000-sio`, iPad Air 2 `j81`).
//!
//! SmartIO is an AppleA7IOP version 1 coprocessor that moves audio (and other) DMA for the MCA
//! blocks. This is the synchronous, polled first phase: it boots the firmware, hands over the
//! shared regions and offers a small command API (`configure`/`submit`/`poll_complete`/`stop`)
//! for the MCA3 playback driver. There is no interrupt handling: every wait polls the RX
//! mailbox with a bounded timeout.
//!
//! It only runs when the device tree has an enabled `apple,t7000-sio` node AND the kernel
//! command line carries the `sio` flag, so a default boot never starts the coprocessor. Nothing
//! here was run on hardware yet.
//!
//! Hardware facts (V1 register table, message layout, setup sequence, DMA protocol) come from
//! the Linux drivers named above; the IOP sees physical addresses (no IOMMU on this node) and is
//! not cache-coherent, so everything it reads is cleaned to the PoC after the CPU writes it.
//!
//! Message layout (64 bit): endpoint 7:0, tag 15:8, opcode 23:16, parameter 31:24, data 63:32.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};
use core::time::Duration;

use crate::arch::cpu::{
    dcache_clean_invalidate_poc, dcache_clean_poc, dcache_invalidate_poc, dcache_line_size,
};
use crate::arch::timer;
use crate::drivers::virtio::dma::DmaBuf;
use crate::dtb::{self, Node};
use crate::mm;
use crate::mm::mmio::MmioRegion;
use crate::sync::{Mutex, Once};
use crate::{bootargs, fs, info, sched, time, warn};

// ---- AppleA7IOP version 1 registers (apple_sio_regs_v1) ----
const REMAP_AP_LO: usize = 0x08;
const REMAP_AP_HI: usize = 0x0c;
const REMAP_IOP_LO: usize = 0x10;
const REMAP_IOP_HI: usize = 0x14;
const REMAP_SIZE_LO: usize = 0x18;
const REMAP_SIZE_HI: usize = 0x1c;
const REMAP_ENABLE: usize = 0x20;
const CPU_CONTROL: usize = 0x28;
const CPU_RUN: u32 = 1 << 4;
const TIME_CONTROL: usize = 0x80c;
const TIME_LO: usize = 0x810;
const TIME_HI: usize = 0x818;
const MBOX: usize = 0x1000;
const MAP_LEN: usize = 0x2000;

// Mailbox registers, relative to `MBOX`.
const MASK_SET: usize = MBOX;
const MASK_CLEAR: usize = MBOX + 0x04;
const TX_STATUS: usize = MBOX + 0x08;
const TX_MESSAGE: usize = MBOX + 0x10;
const RX_STATUS: usize = MBOX + 0x20;
const RX_MESSAGE: usize = MBOX + 0x38;

const MBOX_ENABLE: u32 = 1 << 0;
const MBOX_EMPTY: u32 = 1 << 17;
const MBOX_ERROR: u32 = 0b11 << 18;

// ---- Protocol ----
const OP_SETUP_REGION: u8 = 0x03;
const OP_CONFIGURE: u8 = 0x05;
const OP_SUBMIT: u8 = 0x06;
const OP_STOP: u8 = 0x08;
const OP_ACK: u8 = 0x65;
const OP_DMA_ERROR: u8 = 0x66;
const OP_DMA_COMPLETE: u8 = 0x68;
const OP_ERROR: u8 = 0x6a;
const OP_READY: u8 = 0x6d;
const COMPLETE_TAGGED: u8 = 1 << 7;
const READY_PARAMETER: u8 = 0x03;

/// The firmware keeps 32 response slots per endpoint indexed by tag - 1; the C bitmap is a u32
/// with bit 0 unused (`APPLE_SIO_MAX_TAG` lives in a header that was not provided: 31 assumed).
const MAX_TAG: u8 = 31;

const READY_TIMEOUT_NS: u64 = 5_000_000_000;
const SETUP_TIMEOUT_NS: u64 = 1_000_000_000;
const TX_TIMEOUT_NS: u64 = 200_000_000;
const CONFIG_TIMEOUT_NS: u64 = 1_000_000_000;
const STOP_TIMEOUT_NS: u64 = 200_000_000;
const RX_DRAIN_LIMIT: usize = 256;
const POLL_SLEEP: Duration = Duration::from_micros(200);

// Descriptor rings shared with the firmware.
const DESC0_SIZE: usize = 0x7ff8;
const DESC0_COUNT: usize = 0x0aaa;
const DESC0_SLOT_WORDS: usize = 3;
const DESC0_SLOT_BYTES: usize = DESC0_SLOT_WORDS * 4;
const DESC1_SIZE: usize = 0x10400;
const DESC1_COUNT: u32 = 0x1040;

// DMA command records (apple-sio-dma.c).
const HDR_SLOTS: usize = 6;
const HDR_FLAGS_WORD: usize = 14;
const HDR_SEGMENTS_WORD: usize = 15;
const CFG_SLOTS: usize = 8;
const SEG_BOUNDARY: u64 = 4096;
const MAX_SEGMENTS: usize = DESC0_COUNT - HDR_SLOTS;

/// Firmware images are small (hundreds of KiB); the cap only guards against a bad file.
const MAX_FIRMWARE: usize = 4 * 1024 * 1024;
const DEFAULT_FIRMWARE: &str = "apple/t7000-smartio.bin";

/// Why a SmartIO operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The coprocessor did not answer in time.
    Timeout,
    /// The firmware answered with an error opcode.
    Remote,
    /// No free tag, descriptor slot or DMA memory.
    NoResources,
    /// Endpoint or transfer outside what the T7000 SmartIO serves.
    InvalidArgument,
}

/// Shim record sent with op 5 (`struct apple_sio_dma_config`; word order of
/// `sio_dma_configure`'s `rec[0..8]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DmaConfig {
    pub xfer: u32,
    pub timeout: u32,
    pub fifo: u32,
    pub trigger: u32,
    pub limit: u32,
    pub word5: u32,
    pub frame: u32,
    pub word7: u32,
}

impl DmaConfig {
    /// Record for an MCA TX endpoint on the T7001 (`mca_prepare_slave_config` with
    /// `t7001_mca_hw`, then `sio_dma_valid_depth` for the memory-to-device direction).
    /// `bytes` is the sample width in bytes (2 or 4).
    pub fn mca_tx(bytes: u32, rate: u32, channels: u32) -> Self {
        const FIFO: u32 = 0xcc;
        const TRIGGER: u32 = 0xac;
        let per_ms = (rate * channels / 1000).next_multiple_of(4);
        let req = bytes * per_ms;
        let lo = TRIGGER.min(FIFO - TRIGGER) + 4;
        Self {
            xfer: if bytes == 2 { 0x21 } else { 0x22 },
            timeout: 0,
            fifo: FIFO,
            trigger: TRIGGER,
            limit: if req < lo { lo } else { req.min(FIFO) },
            word5: 0,
            frame: 0,
            word7: 0,
        }
    }
}

/// Endpoints the T7000 ADT describes (MCA0 and MCA3, transmit and receive).
fn endpoint_allowed(ep: u8) -> bool {
    matches!(ep, 0x28..=0x29 | 0x2e..=0x2f)
}

fn msg(ep: u8, tag: u8, op: u8, param: u8, data: u32) -> u64 {
    ep as u64 | (tag as u64) << 8 | (op as u64) << 16 | (param as u64) << 24 | (data as u64) << 32
}

fn msg_ep(m: u64) -> u8 {
    m as u8
}
fn msg_tag(m: u64) -> u8 {
    (m >> 8) as u8
}
fn msg_op(m: u64) -> u8 {
    (m >> 16) as u8
}
fn msg_param(m: u64) -> u8 {
    (m >> 24) as u8
}
fn msg_data(m: u64) -> u32 {
    (m >> 32) as u32
}

fn can_read(status: u32) -> bool {
    status & MBOX_ENABLE != 0 && status & (MBOX_ERROR | MBOX_EMPTY) == 0
}

fn can_write(status: u32) -> bool {
    status & MBOX_ENABLE != 0 && status & MBOX_ERROR == 0 && status & MBOX_EMPTY != 0
}

fn is_ready(m: u64) -> bool {
    msg_ep(m) == 0 && msg_tag(m) == 0 && msg_op(m) == OP_READY && msg_param(m) == READY_PARAMETER
}

/// A submitted transfer waiting for its 0x68.
struct Inflight {
    ep: u8,
    tag: u8,
    first_slot: usize,
    slots: usize,
    pa: u64,
    len: usize,
}

struct Inner {
    regs: MmioRegion,
    /// Kept alive while the coprocessor runs (its remap points here).
    _firmware: DmaBuf,
    ep0_general: DmaBuf,
    ep0_spi: DmaBuf,
    ep3_aux: DmaBuf,
    desc0: DmaBuf,
    desc1: DmaBuf,
    /// Bit n of `tags[ep]`: tag n is in use on that endpoint (bit 0 is never used).
    tags: [u32; 256],
    /// Bit set: Descriptor-0 slot in use.
    desc0_map: [u64; DESC0_COUNT.div_ceil(64)],
    inflight: Vec<Inflight>,
    /// Finished transfers not yet handed out: (endpoint, tag, bytes moved).
    done: Vec<(u8, u8, u32)>,
    errors: u32,
}

impl Inner {
    fn recv(&self) -> Option<u64> {
        can_read(self.regs.read32(RX_STATUS)).then(|| self.regs.read64(RX_MESSAGE))
    }

    /// Writes one message once the inbox is empty (`apple_sio_send`).
    fn send(&self, message: u64) -> Result<(), Error> {
        let deadline = time::now_ns() + TX_TIMEOUT_NS;
        while !can_write(self.regs.read32(TX_STATUS)) {
            if time::now_ns() >= deadline {
                return Err(Error::Timeout);
            }
            core::hint::spin_loop();
        }
        fence(Ordering::Release);
        self.regs.write64(TX_MESSAGE, message);
        Ok(())
    }

    fn tag_alloc(&mut self, ep: u8, fixed: Option<u8>) -> Option<u8> {
        let map = &mut self.tags[ep as usize];
        let tag = match fixed {
            Some(t) if (1..=MAX_TAG).contains(&t) && *map & (1 << t) == 0 => t,
            Some(_) => return None,
            None => {
                let t = (!(*map | 1)).trailing_zeros() as u8;
                if t > MAX_TAG {
                    return None;
                }
                t
            }
        };
        *map |= 1 << tag;
        Some(tag)
    }

    fn tag_free(&mut self, ep: u8, tag: u8) {
        if tag <= MAX_TAG {
            self.tags[ep as usize] &= !(1u32 << tag);
        }
    }

    /// First-fit run of `n` free Descriptor-0 slots, zeroed.
    fn desc0_alloc(&mut self, n: usize) -> Option<usize> {
        if n == 0 || n > DESC0_COUNT {
            return None;
        }
        let used = |m: &[u64], i: usize| m[i / 64] >> (i % 64) & 1 != 0;
        let (mut start, mut run) = (0, 0);
        for i in 0..DESC0_COUNT {
            if used(&self.desc0_map, i) {
                run = 0;
                start = i + 1;
            } else {
                run += 1;
                if run == n {
                    for j in start..start + n {
                        self.desc0_map[j / 64] |= 1 << (j % 64);
                    }
                    for w in 0..n * DESC0_SLOT_WORDS {
                        self.desc0
                            .write::<u32>((start * DESC0_SLOT_WORDS + w) * 4, 0);
                    }
                    return Some(start);
                }
            }
        }
        None
    }

    fn desc0_free(&mut self, first: usize, n: usize) {
        for j in first..(first + n).min(DESC0_COUNT) {
            self.desc0_map[j / 64] &= !(1 << (j % 64));
        }
    }

    fn desc0_word(&self, slot: usize, word: usize, v: u32) {
        self.desc0
            .write::<u32>((slot * DESC0_SLOT_WORDS + word) * 4, v);
    }

    /// Makes `n` slots starting at `first` visible to the IOP.
    fn desc0_clean(&self, first: usize, n: usize) {
        let off = first * DESC0_SLOT_BYTES;
        let line = dcache_line_size();
        let start = off & !(line - 1);
        let end = (off + n * DESC0_SLOT_BYTES + line - 1) & !(line - 1);
        dcache_clean_invalidate_poc(self.desc0.va(start), end - start);
    }

    /// Handles a message nobody is waiting for (`apple_sio_dispatch`, unmatched branch plus the
    /// async completion of a submitted transfer).
    fn dispatch(&mut self, m: u64) {
        let (ep, tag, op) = (msg_ep(m), msg_tag(m), msg_op(m));
        // A 0x68 refers to a command only with parameter bit 7; without it it is the
        // channel-idle notification and its tag is meaningless.
        let tagged = op != OP_DMA_COMPLETE || msg_param(m) & COMPLETE_TAGGED != 0;
        let pos = if tagged {
            self.inflight
                .iter()
                .position(|f| f.ep == ep && f.tag == tag)
        } else {
            None
        };
        match (op, pos) {
            (OP_DMA_COMPLETE, Some(i)) => {
                let f = self.inflight.swap_remove(i);
                if matches!(ep, 0x29 | 0x2f) {
                    let va = crate::mm::layout::DIRECT_MAP_BASE + f.pa as usize;
                    dcache_invalidate_poc(va, f.len);
                }
                self.tag_free(ep, tag);
                self.desc0_free(f.first_slot, f.slots);
                self.done.push((ep, tag, msg_data(m)));
            }
            (OP_DMA_ERROR | OP_ERROR, Some(i)) => {
                let f = self.inflight.swap_remove(i);
                self.tag_free(ep, tag);
                self.desc0_free(f.first_slot, f.slots);
                self.errors += 1;
                warn!("apple-sio: ep {:#x} tag {} failed: {:#x}", ep, tag, m);
            }
            (OP_DMA_ERROR | OP_ERROR, None) => {
                self.errors += 1;
                warn!("apple-sio: ep {:#x} async error {:#x}", ep, m);
            }
            // Acks of async submits and idle notifications.
            _ => {}
        }
    }

    /// Drains the RX mailbox into `dispatch` (bounded).
    fn drain(&mut self) {
        for _ in 0..RX_DRAIN_LIMIT {
            match self.recv() {
                Some(m) => self.dispatch(m),
                None => return,
            }
        }
        warn!("apple-sio: RX queue drain limit reached");
    }

    /// Sends one command and waits for its 0x65 ack, polling (`apple_sio_request`).
    fn request(
        &mut self,
        ep: u8,
        fixed_tag: Option<u8>,
        op: u8,
        param: u8,
        data: u32,
        deadline: u64,
    ) -> Result<(), Error> {
        let tag = self.tag_alloc(ep, fixed_tag).ok_or(Error::NoResources)?;
        let result = self
            .send(msg(ep, tag, op, param, data))
            .and_then(|()| self.wait_ack(ep, tag, deadline));
        self.tag_free(ep, tag);
        result
    }

    fn wait_ack(&mut self, ep: u8, tag: u8, deadline: u64) -> Result<(), Error> {
        loop {
            while let Some(m) = self.recv() {
                if msg_ep(m) == ep && msg_tag(m) == tag {
                    match msg_op(m) {
                        OP_ACK => return Ok(()),
                        OP_ERROR | OP_DMA_ERROR => {
                            warn!("apple-sio: ep {:#x} tag {} rejected: {:#x}", ep, tag, m);
                            return Err(Error::Remote);
                        }
                        _ => {}
                    }
                }
                self.dispatch(m);
            }
            if time::now_ns() >= deadline {
                return Err(Error::Timeout);
            }
            sched::sleep(POLL_SLEEP);
        }
    }

    /// `apple_sio_stop`: halt the CPU and drop the remap. The firmware image must stay alive
    /// until this has run.
    fn stop_cpu(&self) {
        let control = self.regs.read32(CPU_CONTROL);
        self.regs.write32(CPU_CONTROL, control & !CPU_RUN);
        let _ = self.regs.read32(CPU_CONTROL);
        self.regs.write32(REMAP_ENABLE, 0);
    }

    /// Remap, mailbox masks, timebase, then release the CPU (`apple_sio_start`).
    fn start_cpu(&self, fw_pa: u64, fw_len: u64) {
        let r = &self.regs;
        r.write32(REMAP_IOP_LO, 0);
        r.write32(REMAP_IOP_HI, 0);
        r.write32(REMAP_SIZE_LO, fw_len as u32);
        r.write32(REMAP_SIZE_HI, (fw_len >> 32) as u32);
        r.write32(REMAP_AP_LO, fw_pa as u32);
        r.write32(REMAP_AP_HI, (fw_pa >> 32) as u32);
        r.write32(REMAP_ENABLE, 1);

        // Mask everything, then unmask inbox-empty and outbox-not-empty.
        r.write32(MASK_SET, 0x1111);
        r.write32(MASK_CLEAR, 1);
        r.write32(MASK_CLEAR, 0x1000);
        r.write32(RX_STATUS, r.read32(RX_STATUS) | MBOX_ENABLE);
        // V1: the AP enables the A2I/TX FIFO itself (else setup fails with TX status 0x00020000).
        r.write32(TX_STATUS, r.read32(TX_STATUS) | MBOX_ENABLE);

        let control = r.read32(TIME_CONTROL);
        r.write32(TIME_CONTROL, control & !(1 << 1));
        let counter = timer::counter();
        r.write32(TIME_LO, counter as u32);
        r.write32(TIME_HI, (counter >> 32) as u32);
        r.write32(TIME_CONTROL, control | 1 << 1);

        let control = r.read32(CPU_CONTROL);
        r.write32(CPU_CONTROL, control | CPU_RUN);
    }

    fn wait_ready(&mut self) -> Result<(), Error> {
        let deadline = time::now_ns() + READY_TIMEOUT_NS;
        loop {
            while let Some(m) = self.recv() {
                if is_ready(m) {
                    return Ok(());
                }
                warn!("apple-sio: message before ready: {:#x}", m);
            }
            if time::now_ns() >= deadline {
                return Err(Error::Timeout);
            }
            sched::sleep(POLL_SLEEP);
        }
    }

    /// The ten region commands of `apple_sio_submit_setup`, in order, one ack each.
    fn setup_regions(&mut self) -> Result<(), Error> {
        const EPS: [u8; 10] = [0, 0, 0, 0, 3, 3, 0, 0, 0, 0];
        const TAGS: [u8; 10] = [1, 2, 3, 4, 1, 2, 5, 6, 7, 8];
        const PARAMS: [u8; 10] = [0x0f, 0x10, 0x1a, 0x1b, 0x0d, 0x0e, 0x01, 0x02, 0x0b, 0x0c];
        let page = |b: &DmaBuf| (b.pa(0).as_u64() >> 12) as u32;
        let values: [u32; 10] = [
            page(&self.ep0_general),
            0x4000,
            page(&self.ep0_spi),
            0x2000,
            page(&self.ep3_aux),
            0x4000,
            page(&self.desc0),
            DESC0_COUNT as u32,
            page(&self.desc1),
            DESC1_COUNT,
        ];
        let deadline = time::now_ns() + SETUP_TIMEOUT_NS;
        for i in 0..10 {
            self.request(
                EPS[i],
                Some(TAGS[i]),
                OP_SETUP_REGION,
                PARAMS[i],
                values[i],
                deadline,
            )?;
            info!("apple-sio: setup command {} acked", i);
        }
        Ok(())
    }
}

/// A running SmartIO coprocessor.
pub struct Sio {
    inner: Mutex<Inner>,
}

impl Sio {
    /// Sends the endpoint's shim record (op 5) and waits for the ack.
    pub fn configure(&self, endpoint: u8, config: &DmaConfig) -> Result<(), Error> {
        if !endpoint_allowed(endpoint) {
            return Err(Error::InvalidArgument);
        }
        let mut s = self.inner.lock();
        let slot = s.desc0_alloc(CFG_SLOTS).ok_or(Error::NoResources)?;
        let words = [
            config.xfer,
            config.timeout,
            config.fifo,
            config.trigger,
            config.limit,
            config.word5,
            config.frame,
            config.word7,
        ];
        for (i, w) in words.into_iter().enumerate() {
            s.desc0_word(slot, i, w);
        }
        s.desc0_word(slot, HDR_FLAGS_WORD, 0);
        s.desc0_clean(slot, CFG_SLOTS);
        let deadline = time::now_ns() + CONFIG_TIMEOUT_NS;
        let r = s.request(endpoint, None, OP_CONFIGURE, 0, slot as u32, deadline);
        s.desc0_free(slot, CFG_SLOTS);
        r
    }

    /// Queues `len` bytes at physical address `pa` (op 6). The 0x65 ack is not waited for: the
    /// transfer is done when `poll_complete` returns its tag. The memory must stay valid, and
    /// cleaned to the PoC if the CPU wrote it, until then. Returns the tag.
    pub fn submit(&self, endpoint: u8, pa: u64, len: usize) -> Result<u8, Error> {
        if !endpoint_allowed(endpoint) || len == 0 {
            return Err(Error::InvalidArgument);
        }
        // Segments never cross a 4 KiB boundary (iOS splits at pages).
        let end = pa.checked_add(len as u64).ok_or(Error::InvalidArgument)?;
        let nsegs = (end - 1) / SEG_BOUNDARY - pa / SEG_BOUNDARY + 1;
        if nsegs as usize > MAX_SEGMENTS {
            return Err(Error::InvalidArgument);
        }
        let nsegs = nsegs as usize;
        if matches!(endpoint, 0x29 | 0x2f) {
            let va = crate::mm::layout::DIRECT_MAP_BASE
                .checked_add(pa as usize)
                .ok_or(Error::InvalidArgument)?;
            dcache_clean_invalidate_poc(va, len);
        }
        let slots = HDR_SLOTS + nsegs;

        let mut s = self.inner.lock();
        s.drain();
        let first = s.desc0_alloc(slots).ok_or(Error::NoResources)?;
        let Some(tag) = s.tag_alloc(endpoint, None) else {
            s.desc0_free(first, slots);
            return Err(Error::NoResources);
        };
        s.desc0_word(first, HDR_FLAGS_WORD, 0);
        s.desc0_word(first, HDR_SEGMENTS_WORD, nsegs as u32);
        let (mut addr, mut left) = (pa, len as u64);
        for i in 0..nsegs {
            let chunk = left.min(SEG_BOUNDARY - (addr & (SEG_BOUNDARY - 1)));
            let slot = first + HDR_SLOTS + i;
            s.desc0_word(slot, 0, addr as u32);
            s.desc0_word(slot, 1, (addr >> 32) as u32);
            s.desc0_word(slot, 2, chunk as u32);
            addr += chunk;
            left -= chunk;
        }
        s.desc0_clean(first, slots);
        s.inflight.push(Inflight {
            ep: endpoint,
            tag,
            first_slot: first,
            slots,
            pa,
            len,
        });
        if let Err(e) = s.send(msg(endpoint, tag, OP_SUBMIT, 0, first as u32)) {
            s.inflight.pop();
            s.tag_free(endpoint, tag);
            s.desc0_free(first, slots);
            return Err(e);
        }
        Ok(tag)
    }

    /// Drains the RX mailbox and returns the oldest finished transfer of `endpoint` as
    /// `(tag, bytes moved)`. Transfers the firmware rejected are freed, logged and counted in
    /// `errors`, never returned.
    pub fn poll_complete(&self, endpoint: u8) -> Option<(u8, u32)> {
        let mut s = self.inner.lock();
        s.drain();
        let i = s.done.iter().position(|d| d.0 == endpoint)?;
        let (_, tag, bytes) = s.done.remove(i);
        Some((tag, bytes))
    }

    /// Whether the endpoint still has transfers submitted and not completed, or completions not
    /// yet taken with `poll_complete`.
    pub fn busy(&self, endpoint: u8) -> bool {
        let mut s = self.inner.lock();
        s.drain();
        s.inflight.iter().any(|f| f.ep == endpoint) || s.done.iter().any(|d| d.0 == endpoint)
    }

    /// Stops the endpoint (op 8); every queued command then completes and shows up in
    /// `poll_complete`.
    pub fn stop(&self, endpoint: u8) -> Result<(), Error> {
        if !endpoint_allowed(endpoint) {
            return Err(Error::InvalidArgument);
        }
        let mut s = self.inner.lock();
        let deadline = time::now_ns() + STOP_TIMEOUT_NS;
        s.request(endpoint, None, OP_STOP, 0, 0, deadline)
    }

    /// Transfers the firmware reported as failed since boot.
    pub fn errors(&self) -> u32 {
        self.inner.lock().errors
    }
}

static SIO: Once<Sio> = Once::new();

/// The running coprocessor, if `init` started it.
pub fn get() -> Option<&'static Sio> {
    SIO.get()
}

fn enabled(node: &Node<'_>) -> bool {
    node.prop_str("status")
        .is_none_or(|s| s == "okay" || s == "ok")
}

/// Same loader as `z2::load_firmware_file`, with a larger size cap.
fn load_firmware_file(path: &str) -> Option<Vec<u8>> {
    let (file, _) = fs::ops::open(path, vibe_abi::fs::READ).ok()?;
    let size = file.stat().ok()?.size as usize;
    if !(16..=MAX_FIRMWARE).contains(&size) {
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

/// A zeroed DMA region, cleaned so the IOP sees the zeroes.
fn alloc_region(name: &str, size: usize) -> Option<DmaBuf> {
    let buf = DmaBuf::new(size);
    if buf.is_none() {
        warn!("apple-sio: cannot allocate {} ({} bytes)", name, size);
    }
    let buf = buf?;
    dcache_clean_poc(buf.va(0), buf.len());
    Some(buf)
}

/// Boots the SmartIO firmware and runs the region setup. A no-op unless the device tree has an
/// enabled `apple,t7000-sio` node and the command line has `sio`. Needs the VFS (initrd).
pub fn init() {
    let Some(node) = dtb::get().find_compatible("apple,t7000-sio").find(enabled) else {
        return;
    };
    if !bootargs::has("sio") {
        return;
    }
    let Some((reg_pa, _)) = node.reg().next() else {
        warn!("apple-sio: node has no reg");
        return;
    };
    let fw_name = node.prop_str("firmware-name").unwrap_or(DEFAULT_FIRMWARE);
    info!("apple-sio: node at {:#x}, firmware {}", reg_pa, fw_name);

    if let Err(e) = super::pmgr::power_on(&node) {
        warn!("apple-sio: power-on failed: {:?}", e);
        return;
    }
    let Ok(regs) = mm::ioremap(reg_pa as usize, MAP_LEN) else {
        warn!("apple-sio: ioremap failed");
        return;
    };
    if regs.read32(CPU_CONTROL) & CPU_RUN != 0 {
        // vibeOS has no PMGR reset to restart a CPU the boot chain left running.
        warn!("apple-sio: SmartIO CPU is already running, not touching it");
        return;
    }

    let fw_path = alloc::format!("/lib/firmware/{fw_name}");
    let Some(fw) = load_firmware_file(&fw_path) else {
        warn!("apple-sio: firmware {} not found in initrd", fw_path);
        return;
    };
    info!("apple-sio: firmware {} bytes", fw.len());

    // iOS maps the image page-truncated; round up so all of it is mapped.
    let fw_size = fw.len().next_multiple_of(4096);
    let Some(firmware) = DmaBuf::new(fw_size) else {
        warn!("apple-sio: cannot allocate the firmware image");
        return;
    };
    firmware.write_bytes(0, &fw);
    drop(fw);
    dcache_clean_poc(firmware.va(0), firmware.len());

    let (Some(ep0_general), Some(ep0_spi), Some(ep3_aux), Some(desc0), Some(desc1)) = (
        alloc_region("ep0 general", 0x4000),
        alloc_region("ep0 spi", 0x2000),
        alloc_region("ep3 aux", 0x4000),
        alloc_region("descriptor ring 0", DESC0_SIZE),
        alloc_region("descriptor ring 1", DESC1_SIZE),
    ) else {
        return;
    };

    let fw_pa = firmware.pa(0).as_u64();
    let mut inner = Inner {
        regs,
        _firmware: firmware,
        ep0_general,
        ep0_spi,
        ep3_aux,
        desc0,
        desc1,
        tags: [0; 256],
        desc0_map: [0; DESC0_COUNT.div_ceil(64)],
        inflight: Vec::new(),
        done: Vec::new(),
        errors: 0,
    };

    info!("apple-sio: starting the coprocessor");
    inner.start_cpu(fw_pa, fw_size as u64);
    if inner.wait_ready().is_err() {
        warn!("apple-sio: firmware did not become ready, stopping");
        inner.stop_cpu();
        return;
    }
    info!("apple-sio: firmware ready");
    if let Err(e) = inner.setup_regions() {
        warn!("apple-sio: region setup failed ({:?}), stopping", e);
        inner.stop_cpu();
        return;
    }
    info!("apple-sio: shared regions set up, SmartIO running");
    let _ = SIO.set(Sio {
        inner: Mutex::new(inner),
    });
}
