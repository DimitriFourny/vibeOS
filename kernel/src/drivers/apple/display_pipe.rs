//! Opt-in n61 ADP page-flip driver. It preserves firmware modes and panel state.
//!
//! GPL-only source patches are used as facts only: patch 0064 lines 124-145 gives
//! the ADP IRQ/pipe offsets; patch 0065 lines 21-32 documents the untranslated n61
//! display DART stream; patch 0066 lines 20-32 documents pipe0 format 0x52e4;
//! patch 0077 lines 7-14 and 51-57 documents frame-boundary FIFO latching.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::cpu;
use crate::drivers::display::{
    self, DisplayDevice, DisplayError, Framebuffer, ModeInfo, Observer, Rect,
};
use crate::drivers::observer::ObserverSlot;
use crate::dtb;
use crate::irq;
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::{Event, Mutex, SpinLock};
use crate::{error, info, warn};

const IRQ_ENABLE: usize = 0x1028;
const IRQ_STATUS: usize = 0x102c;
const PIPE0_FORMAT: usize = 0x402c;
const PIPE0_BASE: usize = 0x4030;
const PIPE0_STRIDE: usize = 0x4038;
const FIFO: usize = 0x10c0;
const VBI: u32 = 1;
const PACKET_DONE: u32 = 1 << 10;
const FRAME_COUNT: usize = 0x1034;
const DART_TCR: usize = 0x0c;
const MAX_CONSECUTIVE_TIMEOUTS: u32 = 5;

struct State {
    pending: bool,
    seq: u64,
    done: u64,
    flips: u64,
    missed: u64,
    /// VBIs seen while the current flip is pending. The FIFO latches the new base at a
    /// frame boundary, so one VBI per flip is the normal case; only later ones are misses.
    vbis: u32,
    consecutive_timeouts: u32,
    front: u8,
    faulted: bool,
}

struct Pipe {
    regs: MmioRegion,
    draw: Arc<Framebuffer>,
    scan: [Arc<Framebuffer>; 2],
    state: SpinLock<State>,
    present_lock: Mutex<()>,
    event: Event,
    observer: ObserverSlot,
    seq: AtomicU64,
}

pub fn probe() {
    if let Err(reason) = try_probe() {
        warn!("apple-display-pipe: disabled: {}; using simplefb", reason);
    }
}

fn find_dart_phandle(node: &dtb::Node<'_>) -> Option<u32> {
    node.prop_u32("iommus").or_else(|| {
        node.children()
            .find(|c| c.name() == "scanout")
            .and_then(|c| c.prop_u32("iommus"))
    })
}

fn try_probe() -> Result<(), &'static str> {
    let fdt = dtb::get();
    let display = fdt
        .find_compatible("apple,t7000-display-pipe")
        .next()
        .or_else(|| fdt.find_compatible("apple,h7-display-pipe").next());
    let node = display.ok_or("no supported display-pipe node")?;
    let fbnode = fdt
        .find_compatible("simple-framebuffer")
        .next()
        .ok_or("no simple-framebuffer node")?;
    let simple =
        crate::drivers::lfb::parse_simplefb(&fbnode).map_err(|_| "simplefb is unusable")?;
    if simple.mode.format != crate::drivers::display::PixelFormat::Xrgb8888 {
        return Err("simplefb format is not XRGB8888");
    }
    let (pa, len) = node
        .reg()
        .next()
        .ok_or("display-pipe has no register range")?;
    if len < 0x4040 {
        return Err("display-pipe register range is too small");
    }
    let regs =
        mm::ioremap(pa as usize, len as usize).map_err(|_| "cannot map display-pipe registers")?;
    let format = regs.read32(PIPE0_FORMAT);
    let stride = regs.read32(PIPE0_STRIDE);
    if (format != 0x052e4001 && format != 0x053e4001) || stride != simple.mode.stride {
        warn!(
            "apple-display-pipe: format={:#x} stride={} simple_stride={}",
            format, stride, simple.mode.stride
        );
        return Err("pipe0 format or stride differs from firmware mode");
    }
    let irq_spec = node.interrupts().next();
    let spec = irq_spec.ok_or("display-pipe has no interrupt")?;
    let dart_phandle = find_dart_phandle(&node).ok_or("display-pipe has no DART reference")?;
    let dart_node = fdt
        .find_phandle(dart_phandle)
        .ok_or("display-pipe DART phandle is unresolved")?;
    if !dart_node.is_compatible("apple,t7000-dart")
        && !dart_node.is_compatible("apple,s5l8960x-dart")
    {
        return Err("display-pipe DART compatible is unsupported");
    }
    let (dart_pa, dart_len) = dart_node
        .reg()
        .next()
        .ok_or("display DART has no register range")?;
    let dart_regs = mm::ioremap(dart_pa as usize, (dart_len as usize).max(0x1000))
        .map_err(|_| "cannot map display DART registers")?;
    let tcr = dart_regs.read32(DART_TCR);
    if tcr & 0x80 != 0 {
        warn!("apple-display-pipe: dart_tcr={:#x}", tcr);
        return Err("display DART stream is translated; refusing unverified mapping");
    }
    let bytes = simple.mode.stride as u64 * simple.mode.height as u64;
    let in_ram = fdt
        .memory_regions()
        .any(|(b, s)| simple.base >= b && simple.base.saturating_add(bytes) <= b.saturating_add(s));
    let front = Framebuffer::firmware(simple.base, simple.mode, in_ram)
        .map_err(|_| "cannot map firmware framebuffer")?;
    let back = Framebuffer::new_with_mode(simple.mode).ok_or("cannot allocate scanout buffer")?;
    let draw =
        Framebuffer::new_with_mode(simple.mode).ok_or("cannot allocate compositor buffer")?;
    if scanout_iova(simple.base).is_none() {
        return Err("firmware framebuffer PA is outside DART alias window");
    }
    if scanout_iova(back.phys_base().as_usize() as u64).is_none() {
        return Err("allocated scanout PA is outside DART alias window");
    }
    copy_all(&front, &back);
    copy_all(&front, &draw);
    let dev = Box::new(Pipe {
        regs,
        draw: Arc::new(draw),
        scan: [Arc::new(front), Arc::new(back)],
        state: SpinLock::new(State {
            pending: false,
            seq: 0,
            done: 0,
            flips: 0,
            missed: 0,
            vbis: 0,
            consecutive_timeouts: 0,
            front: 0,
            faulted: false,
        }),
        present_lock: Mutex::new(()),
        event: Event::new(),
        observer: ObserverSlot::new(),
        seq: AtomicU64::new(0),
    });
    let ptr = Box::into_raw(dev);
    // SAFETY: `ptr` comes from `Box::into_raw` and remains leaked for the lifetime of the
    // registered display device and interrupt handler unless rolled back on error below.
    let pipe = unsafe { &*ptr };
    if irq::register_spec(spec, irq_handler, ptr as usize).is_err() {
        // SAFETY: `irq::register_spec` failed, so no interrupt handler holds `ptr`; reclaim it.
        unsafe {
            drop(Box::from_raw(ptr));
        }
        return Err("cannot register display interrupt");
    }
    let en = pipe.regs.read32(IRQ_ENABLE);
    pipe.regs.write32(IRQ_ENABLE, en | VBI | PACKET_DONE);
    if !display::register(pipe) {
        irq::unregister(spec.intid);
        pipe.regs.write32(IRQ_ENABLE, en);
        // SAFETY: the IRQ was unregistered and `display::register` failed, so `ptr` is unaliased.
        unsafe {
            drop(Box::from_raw(ptr));
        }
        return Err("display framework already has a primary device");
    }
    info!(
        "apple-display-pipe: pageflip enabled {}x{}; FIFO flips at frame boundary",
        simple.mode.width, simple.mode.height
    );
    let _ = crate::sched::spawn("adp-stats", move || {
        loop {
            crate::sched::sleep(Duration::from_secs(10));
            let s = pipe.state.lock();
            info!(
                "apple-display-pipe: flips={} missed-vblanks={} frame={}",
                s.flips,
                s.missed,
                pipe.regs.read32(FRAME_COUNT)
            );
        }
    });
    Ok(())
}

fn copy_all(src: &Framebuffer, dst: &Framebuffer) {
    assert_eq!(
        src.mode(),
        dst.mode(),
        "display-pipe framebuffer mode mismatch"
    );
    assert!(src.size_bytes() <= dst.page_count() * mm::PAGE_SIZE);
    let words = src.size_bytes() / 4;
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_ptr();
    for i in 0..words {
        // SAFETY: `src` and `dst` have identical mode/size (`words = size_bytes() / 4`), so `i`
        // stays within both mapped 4-byte-aligned framebuffer allocations.
        unsafe {
            dst_ptr
                .add(i)
                .write_volatile(src_ptr.add(i).read_volatile());
        }
    }
    cpu::dcache_clean_poc(dst_ptr as usize, dst.size_bytes());
}

fn copy_rect(src: &Framebuffer, dst: &Framebuffer, r: Rect, mode: ModeInfo) {
    if src.mode() != mode || dst.mode() != mode {
        return;
    }
    let Some(r) = r.clip(mode.width, mode.height) else {
        return;
    };
    let pitch = (mode.stride / 4) as usize;
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_ptr();
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            let i = y as usize * pitch + x as usize;
            // SAFETY: `r` is clipped to `mode.width x mode.height` and both framebuffers share
            // `mode`, so `i` is within both mapped 4-byte-aligned pixel buffers.
            unsafe {
                dst_ptr
                    .add(i)
                    .write_volatile(src_ptr.add(i).read_volatile());
            }
        }
    }
    for y in r.y..r.bottom() {
        let row_offset = y as usize * pitch + r.x as usize;
        // SAFETY: `r` is clipped to `mode`, so `row_offset` and `r.w * 4` stay inside `dst`.
        let row_addr = unsafe { dst_ptr.add(row_offset) } as usize;
        // Clean only the clipped damage span in this row; the display may scan the other pixels.
        cpu::dcache_clean_poc(row_addr, r.w as usize * 4);
    }
}

/// Patch 0065 line 22 states that the untranslated display DART fetches
/// `PA = 0x800000000 + addr`, where `addr` is 32-bit. Do not truncate a PA.
fn scanout_iova(pa: u64) -> Option<u32> {
    let iova = pa.checked_sub(0x8_0000_0000)?;
    u32::try_from(iova).ok()
}

fn irq_handler(_id: u32, ctx: usize) {
    // SAFETY: `ctx` is the leaked `Pipe` pointer registered with this IRQ handler.
    let p = unsafe { &*(ctx as *const Pipe) };
    let status = p.regs.read32(IRQ_STATUS) & (VBI | PACKET_DONE);
    if status == 0 {
        return;
    }
    p.regs.write32(IRQ_STATUS, status);
    if p.state.lock().on_irq(status) {
        p.event.set();
    }
}

impl State {
    /// Accounts one interrupt's `VBI`/`PACKET_DONE` bits; returns true when a pending flip
    /// completed. A VBI without `PACKET_DONE` in the same interrupt is the frame boundary the
    /// flip latches at; only a further VBI with the flip still pending means a missed vblank.
    fn on_irq(&mut self, status: u32) -> bool {
        if !self.pending {
            return false;
        }
        let done = status & PACKET_DONE != 0;
        if status & VBI != 0 && !done {
            self.vbis = self.vbis.saturating_add(1);
            if self.vbis > 1 {
                self.missed = self.missed.saturating_add(1);
            }
        }
        if !done {
            return false;
        }
        self.pending = false;
        self.vbis = 0;
        self.flips = self.flips.saturating_add(1);
        self.front ^= 1;
        true
    }
}

impl DisplayDevice for Pipe {
    fn name(&self) -> &'static str {
        "apple-display-pipe"
    }
    fn fixed_mode(&self) -> bool {
        true
    }
    fn direct_scanout(&self) -> bool {
        true
    }
    fn mode(&self) -> ModeInfo {
        self.draw.mode()
    }
    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.draw.clone()
    }
    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        let _present = self.present_lock.lock();
        let target = {
            let s = self.state.lock();
            if s.faulted {
                return Err(DisplayError::Device);
            }
            s.front ^ 1
        };
        let mode = self.mode();
        let clipped: alloc::vec::Vec<Rect> = damage
            .iter()
            .filter_map(|r| r.clip(mode.width, mode.height))
            .collect();
        // Copy pixels outside `self.state.lock()` so IRQs stay unmasked; `present_lock`
        // serializes `present()` callers and `target` is the inactive scanout buffer.
        for r in &clipped {
            copy_rect(&self.draw, &self.scan[target as usize], *r, mode);
        }
        let Some(addr) = scanout_iova(self.scan[target as usize].phys_base().as_usize() as u64)
        else {
            self.state.lock().faulted = true;
            return Err(DisplayError::Device);
        };
        let seq = {
            let mut s = self.state.lock();
            self.event.reset();
            self.regs.write32(
                FIFO,
                (1 << 31) | (1 << 30) | (2 << 16) | ((s.seq as u32) & 0xffff),
            );
            self.regs.write32(FIFO, (1 << 16) | PIPE0_BASE as u32);
            self.regs.write32(FIFO, addr);
            s.seq = s.seq.wrapping_add(1);
            s.pending = true;
            s.vbis = 0;
            s.seq
        };
        if !self.event.wait_timeout(Duration::from_millis(100)) {
            let (timeouts, faulted) = {
                let mut state = self.state.lock();
                state.pending = false;
                state.vbis = 0;
                state.missed = state.missed.saturating_add(1);
                state.consecutive_timeouts = state.consecutive_timeouts.saturating_add(1);
                if state.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                    state.faulted = true;
                }
                (state.consecutive_timeouts, state.faulted)
            };
            if faulted {
                error!(
                    "apple-display-pipe: {} consecutive page-flip timeouts; disabling device",
                    timeouts
                );
            } else {
                warn!(
                    "apple-display-pipe: page-flip timeout ({}/{})",
                    timeouts, MAX_CONSECUTIVE_TIMEOUTS
                );
            }
            return Err(DisplayError::Device);
        }
        let inactive = {
            let state = self.state.lock();
            state.front ^ 1
        };
        // Sync the inactive back scanout buffer with IRQs unmasked before publishing completion.
        for r in &clipped {
            copy_rect(&self.draw, &self.scan[inactive as usize], *r, mode);
        }
        {
            let mut state = self.state.lock();
            state.done = seq;
            state.consecutive_timeouts = 0;
        }
        self.seq.store(seq, Ordering::Release);
        self.observer.notify();
        Ok(seq)
    }
    fn presented_seq(&self) -> u64 {
        self.state.lock().done
    }
    fn wait_presented(&self) {
        self.event.wait();
    }
    fn set_cursor(&self, _: &[u32], _: u32, _: u32) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }
    fn hide_cursor(&self) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }
    fn move_cursor(&self, _: u32, _: u32) -> Result<(), DisplayError> {
        Err(DisplayError::Unsupported)
    }
    fn set_mode(&self, _: u32, _: u32) -> Result<ModeInfo, DisplayError> {
        Err(DisplayError::Unsupported)
    }
    fn preferred_mode(&self) -> Option<(u32, u32)> {
        None
    }
    fn set_observer(&self, o: Option<Observer>) {
        self.observer.set(o);
    }
}

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_display_pipe_finds_scanout_dart_phandle() {
        use vibe_fdt::tree::{Tree, cells};

        // Orchard layout: `iommus` lives on the `scanout` child node.
        let mut orchard = Tree::new();
        let disp = orchard.root.child_or_insert("display-controller@206200000");
        disp.set_prop("compatible", b"apple,t7000-display-pipe\0");
        let scanout = disp.child_or_insert("scanout");
        scanout.set_prop("iommus", &cells(&[42, 0, 42, 1]));
        let blob_orchard = orchard.to_blob();
        let fdt_orchard = vibe_fdt::Fdt::new(&blob_orchard).unwrap();
        let node_orchard = fdt_orchard
            .find_compatible("apple,t7000-display-pipe")
            .next()
            .unwrap();
        assert_eq!(find_dart_phandle(&node_orchard), Some(42));

        // Legacy layout: `iommus` directly on the display-pipe node.
        let mut legacy = Tree::new();
        let disp = legacy.root.child_or_insert("display-controller@206200000");
        disp.set_prop("compatible", b"apple,t7000-display-pipe\0");
        disp.set_prop("iommus", &cells(&[7, 0]));
        let blob_legacy = legacy.to_blob();
        let fdt_legacy = vibe_fdt::Fdt::new(&blob_legacy).unwrap();
        let node_legacy = fdt_legacy
            .find_compatible("apple,t7000-display-pipe")
            .next()
            .unwrap();
        assert_eq!(find_dart_phandle(&node_legacy), Some(7));
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_display_pipe_preserves_padded_stride() {
        let mode = ModeInfo {
            width: 750,
            height: 8,
            stride: 3072,
            format: crate::drivers::display::PixelFormat::Xrgb8888,
        };
        let src = Framebuffer::new_with_mode(mode).expect("padded src fb");
        let dst = Framebuffer::new_with_mode(mode).expect("padded dst fb");
        assert_eq!(src.mode().stride, 3072);
        assert_eq!(src.size_bytes(), 3072 * 8);
        assert!(dst.page_count() * mm::PAGE_SIZE >= src.size_bytes());

        src.fill_rect(Rect::new(0, 0, 750, 8), 0x000d_1117);
        src.put(749, 7, 0x00ab_cdef);
        copy_all(&src, &dst);

        let pitch = (mode.stride / 4) as usize;
        // SAFETY: `dst` backs `size_bytes() / 4` pixels (`8 * 768` u32s).
        let pixels = unsafe { core::slice::from_raw_parts(dst.as_ptr(), dst.size_bytes() / 4) };
        assert_eq!(pixels[0], 0x000d_1117);
        assert_eq!(pixels[7 * pitch + 749], 0x00ab_cdef);

        assert!(
            Framebuffer::new_with_mode(ModeInfo {
                stride: 2996,
                ..mode
            })
            .is_none()
        );
        assert!(
            Framebuffer::new_with_mode(ModeInfo {
                stride: 3074,
                ..mode
            })
            .is_none()
        );
    }
);

#[cfg(feature = "selftest")]
crate::ktest!(
    fn apple_display_pipe_counts_only_extra_vblanks_as_missed() {
        let mut s = State {
            pending: true,
            seq: 1,
            done: 0,
            flips: 0,
            missed: 0,
            vbis: 0,
            consecutive_timeouts: 0,
            front: 0,
            faulted: false,
        };
        // Normal flip: the latching VBI, then PACKET_DONE.
        assert!(!s.on_irq(VBI));
        assert!(s.on_irq(PACKET_DONE));
        assert_eq!((s.flips, s.missed, s.front, s.pending), (1, 0, 1, false));
        // Both bits in one interrupt: no miss.
        s.pending = true;
        assert!(s.on_irq(VBI | PACKET_DONE));
        assert_eq!((s.flips, s.missed), (2, 0));
        // Idle VBIs are ignored.
        assert!(!s.on_irq(VBI));
        assert_eq!(s.missed, 0);
        // Two extra frame boundaries before completion: two misses.
        s.pending = true;
        assert!(!s.on_irq(VBI));
        assert!(!s.on_irq(VBI));
        assert!(!s.on_irq(VBI));
        assert!(s.on_irq(PACKET_DONE));
        assert_eq!((s.flips, s.missed, s.vbis), (3, 2, 0));
    }
);
