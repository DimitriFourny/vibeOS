//! virtio-gpu, 2D subset: one scanout backed by a guest framebuffer, damage-rectangle presents
//! and a hardware cursor.
//!
//! Control queue commands are serialised by `ctrl` (a sleeping mutex). Synchronous commands
//! (resource setup, cursor image upload) wait for their response; presents are asynchronous:
//! the TRANSFER_TO_HOST_2D + RESOURCE_FLUSH pairs for all damage rectangles go into one of two
//! preallocated command buffers, are published together, notified once, and complete with a
//! single interrupt (`defer_irq_to_last`). `present` only sleeps when it needs a command buffer
//! whose previous present is still in flight.
//!
//! QEMU's control queue has only 64 entries, so commands use indirect descriptors (one ring
//! entry each) when offered, and every control-queue user (they all hold `ctrl`) makes room by
//! reclaiming its own in-flight batches rather than by waiting for space it holds itself.
//!
//! The cursor queue is fire-and-forget: commands are tiny, the device never answers them, so its
//! interrupts are disabled and used slots are reclaimed lazily on the next cursor command.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::drivers::display::{
    self, CURSOR_SIZE, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect,
};
use crate::drivers::observer::{Observer, ObserverSlot};
use crate::mm::{PAGE_SIZE, PhysAddr};
use crate::sync::{Mutex, Once, SpinLock};
use crate::{info, warn};

use super::dma::DmaBuf;
use super::mmio::{INT_CONFIG_CHANGE, feature};
use super::{
    Buf, Driver, Transport, VirtioError, Virtqueue, device_id, irq_ctx, leak, register_irq,
};

pub const DRIVER: Driver = Driver {
    device_id: device_id::GPU,
    name: "virtio-gpu",
    probe,
};

mod cmd {
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    pub const RESOURCE_UNREF: u32 = 0x0102;
    pub const SET_SCANOUT: u32 = 0x0103;
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    pub const UPDATE_CURSOR: u32 = 0x0300;
    pub const MOVE_CURSOR: u32 = 0x0301;
    pub const RESP_OK_NODATA: u32 = 0x1100;
    pub const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
}

const FORMAT_B8G8R8A8: u32 = 1;
const FORMAT_B8G8R8X8: u32 = 2;

const CFG_EVENTS_READ: usize = 0;
const CFG_EVENTS_CLEAR: usize = 4;
const CFG_NUM_SCANOUTS: usize = 8;
const EVENT_DISPLAY: u32 = 1;

/// `virtio_gpu_ctrl_hdr`.
const HDR: usize = 24;
/// Response area inside the synchronous command page.
const RESP_OFF: usize = 2048;
const DISPLAY_INFO_LEN: usize = HDR + 16 * 24;
/// `virtio_gpu_mem_entry`: address, length, padding.
const MEM_ENTRY: usize = 16;

/// Damage rectangles per present; more are merged into their bounding box.
pub const MAX_RECTS: usize = 16;
/// Bytes per rectangle in a batch buffer: transfer @0, resp @64, flush @128, resp @192,
/// indirect tables @224 and @256.
const SLOT: usize = 320;
const NBATCH: usize = 2;
const CURSOR_SLOT: usize = 64;
const CURSOR_BYTES: usize = (CURSOR_SIZE * CURSOR_SIZE * 4) as usize;

const DEFAULT_MODE: (u32, u32) = (1280, 800);

struct Batch {
    buf: DmaBuf,
    heads: Vec<u16>,
    seq: u64,
}

struct Ctrl {
    cmd: DmaBuf,
    /// `virtio_gpu_mem_entry` list of a RESOURCE_ATTACH_BACKING (`display::MAX_RUNS` fit).
    entries: DmaBuf,
    batches: [Batch; NBATCH],
    next: usize,
    fb: Arc<Framebuffer>,
    fb_res: u32,
    next_res: u32,
    cursor_res: u32,
    cursor_img: DmaBuf,
    seq: u64,
}

#[derive(Clone, Copy)]
struct CursorCmd {
    ty: u32,
    x: u32,
    y: u32,
    res: u32,
    hot: (u32, u32),
}

enum CursorOp {
    Update { res: u32, hot: (u32, u32) },
    Move { x: u32, y: u32 },
}

struct Cursor {
    buf: DmaBuf,
    /// Bit i set = command slot i free.
    free: u64,
    x: u32,
    y: u32,
    visible: bool,
    pending: Option<CursorCmd>,
}

pub struct VirtioGpu {
    t: Transport,
    ctrlq: Virtqueue,
    cursorq: Virtqueue,
    ctrl: Mutex<Ctrl>,
    cursor: SpinLock<Cursor>,
    cursor_res: AtomicU32,
    fb: SpinLock<Arc<Framebuffer>>,
    /// `(seq, last head)` of each in-flight batch (seq 0 = slot empty), for IRQ-side tracking.
    inflight: SpinLock<[(u64, u16); NBATCH]>,
    presented: AtomicU64,
    mode_event: AtomicBool,
    preferred: AtomicU64,
    observer: ObserverSlot,
    indirect: bool,
    max_rects: usize,
    /// Commands the device answered with an error.
    errors: AtomicU64,
}

static GPU: Once<&'static VirtioGpu> = Once::new();

/// The virtio-gpu device (for diagnostics; everything else goes through `display::get()`).
pub fn device() -> Option<&'static VirtioGpu> {
    GPU.get().copied()
}

fn hdr(b: &DmaBuf, off: usize, ty: u32) {
    b.write::<u32>(off, ty);
    b.write::<u32>(off + 4, 0); // flags
    b.write::<u64>(off + 8, 0); // fence id
    b.write::<u32>(off + 16, 0); // ctx id + ring idx + padding
    b.write::<u32>(off + 20, 0);
}

fn rect(b: &DmaBuf, off: usize, r: Rect) {
    b.write::<u32>(off, r.x);
    b.write::<u32>(off + 4, r.y);
    b.write::<u32>(off + 8, r.w);
    b.write::<u32>(off + 12, r.h);
}

fn probe(mut t: Transport) -> Result<(), VirtioError> {
    if !display::wanted("virtio") {
        info!("virtio-gpu: not used (display= names another driver)");
        return Ok(());
    }
    t.negotiate(feature::RING_EVENT_IDX | feature::RING_INDIRECT_DESC)?;
    let scanouts = t.config_read32(CFG_NUM_SCANOUTS);
    let ctrlq = t.setup_queue(0, 256)?;
    let indirect = t.has_feature(feature::RING_INDIRECT_DESC);
    // Two batches of `max_rects` must fit besides one synchronous command (2 descriptors).
    let per_rect = if indirect { 2 } else { 4 };
    let max_rects = ((ctrlq.size() as usize - 2) / (2 * per_rect)).clamp(1, MAX_RECTS);
    let cursorq = t.setup_queue(1, 64)?;
    cursorq.disable_irq();
    let nslots = (cursorq.size() as usize).min(64);
    let no_mem = || VirtioError::NoMemory;
    let batch = || -> Result<Batch, VirtioError> {
        Ok(Batch {
            buf: DmaBuf::new(MAX_RECTS * SLOT).ok_or(no_mem())?,
            heads: Vec::with_capacity(2 * max_rects),
            seq: 0,
        })
    };
    let placeholder = Arc::new(Framebuffer::new(1, 1, PixelFormat::Xrgb8888).ok_or(no_mem())?);
    let g = leak(VirtioGpu {
        ctrl: Mutex::new(Ctrl {
            cmd: DmaBuf::new(4096).ok_or(no_mem())?,
            entries: DmaBuf::new(display::MAX_RUNS * MEM_ENTRY).ok_or(no_mem())?,
            batches: [batch()?, batch()?],
            next: 0,
            fb: placeholder.clone(),
            fb_res: 0,
            next_res: 1,
            cursor_res: 0,
            cursor_img: DmaBuf::new(CURSOR_BYTES).ok_or(no_mem())?,
            seq: 0,
        }),
        cursor: SpinLock::new(Cursor {
            buf: DmaBuf::new(nslots * CURSOR_SLOT).ok_or(no_mem())?,
            free: if nslots == 64 {
                u64::MAX
            } else {
                (1u64 << nslots) - 1
            },
            x: 0,
            y: 0,
            visible: false,
            pending: None,
        }),
        cursor_res: AtomicU32::new(0),
        fb: SpinLock::new(placeholder),
        inflight: SpinLock::new([(0, 0); NBATCH]),
        presented: AtomicU64::new(0),
        mode_event: AtomicBool::new(false),
        preferred: AtomicU64::new(0),
        observer: ObserverSlot::new(),
        errors: AtomicU64::new(0),
        indirect,
        max_rects,
        t,
        ctrlq,
        cursorq,
    });
    register_irq(&g.t, gpu_irq, g)?;
    g.t.driver_ok();
    g.setup().map_err(|_| VirtioError::DeviceError)?;
    let m = g.mode();
    info!(
        "virtio-gpu: display {}x{} (stride {}, {} scanout(s), queues {}/{}), framebuffer {} KiB at {}",
        m.width,
        m.height,
        m.stride,
        scanouts,
        g.ctrlq.size(),
        g.cursorq.size(),
        g.framebuffer().page_count() * 4,
        g.framebuffer().phys_base()
    );
    let _ = GPU.set(g);
    display::register(g);
    Ok(())
}

fn gpu_irq(_intid: u32, ctx: usize) {
    // SAFETY: registered by `probe` with a leaked `VirtioGpu`.
    let g: &VirtioGpu = unsafe { irq_ctx(ctx) };
    let s = g.t.ack_interrupt();
    let mut notify = false;
    if s & INT_CONFIG_CHANGE != 0 {
        let ev = g.t.config_read32(CFG_EVENTS_READ);
        if ev & EVENT_DISPLAY != 0 {
            g.t.config_write32(CFG_EVENTS_CLEAR, EVENT_DISPLAY);
            g.mode_event.store(true, Ordering::Release);
            notify = true;
        }
    }
    if g.ctrlq.complete_irq() > 0 && g.track_presented() {
        notify = true;
    }
    g.cursor_irq();
    if notify {
        g.observer.notify();
    }
}

impl VirtioGpu {
    /// Initial display setup: mode, scanout framebuffer (presented once, black), cursor
    /// resource.
    fn setup(&self) -> Result<(), DisplayError> {
        let mut c = self.ctrl.lock();
        let (w, h) = self.display_info(&mut c).unwrap_or(DEFAULT_MODE);
        let (fb, res) = self.create_scanout(&mut c, w, h)?;
        c.fb = fb.clone();
        c.fb_res = res;
        *self.fb.lock() = fb;
        display::update_screen_size(c.fb.mode());
        let cres = c.next_res;
        c.next_res += 1;
        self.create_resource(&mut c, cres, FORMAT_B8G8R8A8, CURSOR_SIZE, CURSOR_SIZE)?;
        let run = (c.cursor_img.pa(0), CURSOR_BYTES);
        self.attach_backing(&mut c, cres, [run].into_iter())?;
        c.cursor_res = cres;
        self.cursor_res.store(cres, Ordering::Relaxed);
        drop(c);
        self.present(&[Rect::new(0, 0, w, h)])?;
        self.wait_presented();
        Ok(())
    }

    // --- synchronous control commands ------------------------------------------------------

    /// Sends the request at `c.cmd[0..req_len]`, waits, returns the response type.
    fn sync_cmd(&self, c: &mut Ctrl, req_len: usize, resp_len: usize) -> u32 {
        self.sync_cmd_entries(c, req_len, 0, resp_len)
    }

    /// Like [`sync_cmd`](Self::sync_cmd), the request continuing with `c.entries[0..entries_len]`
    /// (none if 0).
    fn sync_cmd_entries(
        &self,
        c: &mut Ctrl,
        req_len: usize,
        entries_len: usize,
        resp_len: usize,
    ) -> u32 {
        let req = Buf::out(c.cmd.pa(0), req_len as u32);
        let resp = Buf::inp(c.cmd.pa(RESP_OFF), resp_len as u32);
        let with = [req, Buf::out(c.entries.pa(0), entries_len as u32), resp];
        let bufs = if entries_len == 0 {
            &[req, resp][..]
        } else {
            &with[..]
        };
        c.cmd.write::<u32>(RESP_OFF, 0);
        self.make_room(c, bufs.len() as u16);
        match self.ctrlq.add(bufs, 0) {
            Ok(h) => {
                self.ctrlq.kick();
                self.ctrlq.wait(h);
                c.cmd.read::<u32>(RESP_OFF)
            }
            Err(_) => 0,
        }
    }

    /// Frees at least `n` control-queue descriptors by reclaiming in-flight presents (oldest
    /// first). Every descriptor in use belongs to one of them: synchronous commands complete
    /// before `ctrl` is released.
    fn make_room(&self, c: &mut Ctrl, n: u16) {
        for k in 0..NBATCH {
            if self.ctrlq.num_free() >= n {
                return;
            }
            self.reclaim(c, (c.next + k) % NBATCH);
        }
    }

    /// Publishes one command (request + response buffers) of a batch.
    fn add_cmd(&self, b: &Batch, table: usize, chain: &[Buf]) -> Option<u16> {
        if self.indirect {
            self.ctrlq.add_indirect(&b.buf, table, chain, 0).ok()
        } else {
            self.ctrlq.add(chain, 0).ok()
        }
    }

    /// Commands the device rejected since boot (should stay 0).
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn check(&self, what: &str, ty: u32) -> Result<(), DisplayError> {
        if ty == cmd::RESP_OK_NODATA {
            Ok(())
        } else {
            self.errors.fetch_add(1, Ordering::Relaxed);
            warn!("virtio-gpu: {} failed: response {:#x}", what, ty);
            Err(DisplayError::Device)
        }
    }

    fn display_info(&self, c: &mut Ctrl) -> Option<(u32, u32)> {
        hdr(&c.cmd, 0, cmd::GET_DISPLAY_INFO);
        if self.sync_cmd(c, HDR, DISPLAY_INFO_LEN) != cmd::RESP_OK_DISPLAY_INFO {
            return None;
        }
        let p = RESP_OFF + HDR; // pmodes[0]
        let (w, h) = (c.cmd.read::<u32>(p + 8), c.cmd.read::<u32>(p + 12));
        let enabled = c.cmd.read::<u32>(p + 16) != 0;
        (enabled && w > 0 && h > 0).then_some((w, h))
    }

    fn create_resource(
        &self,
        c: &mut Ctrl,
        res: u32,
        fmt: u32,
        w: u32,
        h: u32,
    ) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::RESOURCE_CREATE_2D);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, fmt);
        c.cmd.write::<u32>(HDR + 8, w);
        c.cmd.write::<u32>(HDR + 12, h);
        self.check("RESOURCE_CREATE_2D", self.sync_cmd(c, HDR + 16, HDR))
    }

    /// Attaches the runs `(address, bytes)` (in order, at most `display::MAX_RUNS`) as the
    /// backing of `res`.
    fn attach_backing(
        &self,
        c: &mut Ctrl,
        res: u32,
        runs: impl Iterator<Item = (PhysAddr, usize)>,
    ) -> Result<(), DisplayError> {
        let mut n = 0;
        for (pa, len) in runs {
            if n == display::MAX_RUNS {
                return Err(DisplayError::InvalidArgument);
            }
            let e = n * MEM_ENTRY;
            c.entries.write::<u64>(e, pa.as_u64());
            c.entries.write::<u32>(e + 8, len as u32);
            c.entries.write::<u32>(e + 12, 0);
            n += 1;
        }
        hdr(&c.cmd, 0, cmd::RESOURCE_ATTACH_BACKING);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, n as u32);
        let ty = self.sync_cmd_entries(c, HDR + 8, n * MEM_ENTRY, HDR);
        self.check("RESOURCE_ATTACH_BACKING", ty)
    }

    fn set_scanout(&self, c: &mut Ctrl, res: u32, r: Rect) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::SET_SCANOUT);
        rect(&c.cmd, HDR, r);
        c.cmd.write::<u32>(HDR + 16, 0); // scanout id
        c.cmd.write::<u32>(HDR + 20, res);
        self.check("SET_SCANOUT", self.sync_cmd(c, HDR + 24, HDR))
    }

    fn unref(&self, c: &mut Ctrl, res: u32) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::RESOURCE_UNREF);
        c.cmd.write::<u32>(HDR, res);
        c.cmd.write::<u32>(HDR + 4, 0);
        self.check("RESOURCE_UNREF", self.sync_cmd(c, HDR + 8, HDR))
    }

    fn transfer_sync(
        &self,
        c: &mut Ctrl,
        res: u32,
        r: Rect,
        offset: u64,
    ) -> Result<(), DisplayError> {
        hdr(&c.cmd, 0, cmd::TRANSFER_TO_HOST_2D);
        rect(&c.cmd, HDR, r);
        c.cmd.write::<u64>(HDR + 16, offset);
        c.cmd.write::<u32>(HDR + 24, res);
        c.cmd.write::<u32>(HDR + 28, 0);
        self.check("TRANSFER_TO_HOST_2D", self.sync_cmd(c, HDR + 32, HDR))
    }

    /// New framebuffer + resource attached to scanout 0.
    fn create_scanout(
        &self,
        c: &mut Ctrl,
        w: u32,
        h: u32,
    ) -> Result<(Arc<Framebuffer>, u32), DisplayError> {
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return Err(DisplayError::InvalidArgument);
        }
        let fb = Framebuffer::new_pieced(w, h, PixelFormat::Xrgb8888);
        let fb = Arc::new(fb.ok_or(DisplayError::NoMemory)?);
        let res = c.next_res;
        c.next_res += 1;
        self.create_resource(c, res, FORMAT_B8G8R8X8, w, h)?;
        // The device's backing is exactly the pixels: the last run is cut at `size_bytes`.
        let mut left = fb.size_bytes();
        let runs = fb.runs().map(|(pa, pages)| {
            let len = (pages * PAGE_SIZE).min(left);
            left -= len;
            (pa, len)
        });
        let r = self
            .attach_backing(c, res, runs)
            .and_then(|()| self.set_scanout(c, res, Rect::new(0, 0, w, h)));
        if let Err(e) = r {
            let _ = self.unref(c, res);
            return Err(e);
        }
        let n = fb.runs().count();
        if n > 1 {
            info!(
                "virtio-gpu: {}x{} framebuffer in {} runs (no free run of {} KiB)",
                w,
                h,
                n,
                fb.page_count() * PAGE_SIZE / 1024
            );
        }
        Ok((fb, res))
    }

    // --- presents --------------------------------------------------------------------------

    /// Waits for batch `bi` (if in flight), checks its responses and frees its descriptors.
    fn reclaim(&self, c: &mut Ctrl, bi: usize) {
        let Some(&last) = c.batches[bi].heads.last() else {
            return;
        };
        self.ctrlq.wait_done(last);
        let advanced = {
            let mut inf = self.inflight.lock();
            inf[bi] = (0, 0);
            self.presented
                .fetch_max(c.batches[bi].seq, Ordering::AcqRel)
                < c.batches[bi].seq
        };
        let mut errors = 0;
        let b = &mut c.batches[bi];
        for (i, &h) in b.heads.iter().enumerate() {
            self.ctrlq.wait(h);
            if b.buf.read::<u32>((i / 2) * SLOT + 64 + (i % 2) * 128) != cmd::RESP_OK_NODATA {
                errors += 1;
            }
        }
        b.heads.clear();
        if errors > 0 && self.errors.fetch_add(errors, Ordering::Relaxed) == 0 {
            warn!(
                "virtio-gpu: present rejected by the device ({} commands)",
                errors
            );
        }
        if advanced {
            self.observer.notify();
        }
    }

    /// IRQ side: advances `presented` for batches whose last command completed.
    fn track_presented(&self) -> bool {
        let mut adv = false;
        let mut inf = self.inflight.lock();
        for e in inf.iter_mut() {
            if e.0 != 0 && self.ctrlq.is_done(e.1) {
                adv |= self.presented.fetch_max(e.0, Ordering::AcqRel) < e.0;
                *e = (0, 0);
            }
        }
        adv
    }

    /// Queues a cursor command without ever blocking. When all command slots are in flight
    /// (the device drains the cursor queue asynchronously), the command is kept as `pending`,
    /// coalesced with later ones (a move updates a pending update's position; an update
    /// replaces anything pending), and the cursor-queue interrupt is armed to send it.
    fn cursor_op(&self, op: CursorOp) -> Result<(), DisplayError> {
        let mut cs = self.cursor.lock();
        let mut cmd = match op {
            CursorOp::Update { res, hot } => {
                cs.visible = res != 0;
                CursorCmd {
                    ty: cmd::UPDATE_CURSOR,
                    x: cs.x,
                    y: cs.y,
                    res,
                    hot,
                }
            }
            CursorOp::Move { x, y } => {
                cs.x = x;
                cs.y = y;
                let res = if cs.visible {
                    self.cursor_res.load(Ordering::Relaxed)
                } else {
                    0
                };
                CursorCmd {
                    ty: cmd::MOVE_CURSOR,
                    x,
                    y,
                    res,
                    hot: (0, 0),
                }
            }
        };
        if let Some(p) = cs.pending.take()
            && p.ty == cmd::UPDATE_CURSOR
            && cmd.ty == cmd::MOVE_CURSOR
        {
            cmd = CursorCmd {
                x: cmd.x,
                y: cmd.y,
                ..p
            };
        }
        let sent = self.cursor_submit(&mut cs, cmd);
        drop(cs);
        if sent {
            self.cursorq.kick();
        }
        Ok(())
    }

    /// Submits `cmd` or parks it in `pending`. Returns whether it was submitted.
    fn cursor_submit(&self, cs: &mut Cursor, cmd: CursorCmd) -> bool {
        loop {
            while let Some((slot, _)) = self.cursorq.pop_used() {
                cs.free |= 1 << slot;
            }
            if cs.free != 0 {
                let slot = cs.free.trailing_zeros() as usize;
                let off = slot * CURSOR_SLOT;
                hdr(&cs.buf, off, cmd.ty);
                cs.buf.write::<u32>(off + 24, 0); // scanout
                cs.buf.write::<u32>(off + 28, cmd.x);
                cs.buf.write::<u32>(off + 32, cmd.y);
                cs.buf.write::<u32>(off + 36, 0);
                cs.buf.write::<u32>(off + 40, cmd.res);
                cs.buf.write::<u32>(off + 44, cmd.hot.0);
                cs.buf.write::<u32>(off + 48, cmd.hot.1);
                cs.buf.write::<u32>(off + 52, 0);
                let b = [Buf::out(cs.buf.pa(off), 56)];
                if self.cursorq.add(&b, slot).is_ok() {
                    cs.free &= !(1 << slot);
                    return true;
                }
            }
            cs.pending = Some(cmd);
            if self.cursorq.enable_irq() {
                return false;
            }
            // The device used slots while we armed the interrupt: reclaim and retry.
            cs.pending = None;
        }
    }

    /// IRQ side of the cursor queue: sends a parked command, disarms when nothing is left.
    fn cursor_irq(&self) {
        let mut cs = self.cursor.lock();
        let sent = match cs.pending.take() {
            Some(p) => self.cursor_submit(&mut cs, p),
            None => false,
        };
        if cs.pending.is_none() {
            self.cursorq.disable_irq();
        }
        drop(cs);
        if sent {
            self.cursorq.kick();
        }
    }
}

impl DisplayDevice for VirtioGpu {
    fn name(&self) -> &'static str {
        "virtio-gpu"
    }

    fn mode(&self) -> ModeInfo {
        self.fb.lock().mode()
    }

    fn framebuffer(&self) -> Arc<Framebuffer> {
        self.fb.lock().clone()
    }

    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError> {
        let mut c = self.ctrl.lock();
        let m = c.fb.mode();
        let mut rects = [Rect::default(); MAX_RECTS];
        let max = self.max_rects;
        let mut n = 0;
        for r in damage.iter().filter_map(|r| r.clip(m.width, m.height)) {
            if n < max {
                rects[n] = r;
                n += 1;
            } else {
                rects[max - 1] = rects[max - 1].union(&r);
            }
        }
        if n == 0 {
            return Ok(c.seq);
        }
        let bi = c.next;
        c.next = (bi + 1) % NBATCH;
        self.reclaim(&mut c, bi);
        let per_cmd = if self.indirect { 1 } else { 2 };
        self.make_room(&mut c, (2 * n * per_cmd) as u16);
        c.seq += 1;
        let (seq, res) = (c.seq, c.fb_res);
        let b = &mut c.batches[bi];
        b.seq = seq;
        for (i, r) in rects[..n].iter().enumerate() {
            let base = i * SLOT;
            let t = &b.buf;
            hdr(t, base, cmd::TRANSFER_TO_HOST_2D);
            rect(t, base + HDR, *r);
            t.write::<u64>(
                base + HDR + 16,
                r.y as u64 * m.stride as u64 + r.x as u64 * 4,
            );
            t.write::<u32>(base + HDR + 24, res);
            t.write::<u32>(base + HDR + 28, 0);
            hdr(t, base + 128, cmd::RESOURCE_FLUSH);
            rect(t, base + 128 + HDR, *r);
            t.write::<u32>(base + 128 + HDR + 16, res);
            t.write::<u32>(base + 128 + HDR + 20, 0);
            let xfer = [Buf::out(t.pa(base), 56), Buf::inp(t.pa(base + 64), 24)];
            let flush = [
                Buf::out(t.pa(base + 128), 48),
                Buf::inp(t.pa(base + 192), 24),
            ];
            for (k, chain) in [&xfer, &flush].into_iter().enumerate() {
                let h = self
                    .add_cmd(b, base + 224 + 32 * k, chain)
                    .ok_or(DisplayError::Device)?;
                b.heads.push(h);
            }
        }
        let last = *b.heads.last().unwrap_or(&0);
        self.inflight.lock()[bi] = (seq, last);
        self.ctrlq.defer_irq_to_last();
        self.ctrlq.kick();
        drop(c);
        if self.track_presented() {
            self.observer.notify();
        }
        Ok(seq)
    }

    fn presented_seq(&self) -> u64 {
        self.presented.load(Ordering::Acquire)
    }

    fn wait_presented(&self) {
        let mut c = self.ctrl.lock();
        // Oldest first.
        let first = c.next;
        for k in 0..NBATCH {
            self.reclaim(&mut c, (first + k) % NBATCH);
        }
    }

    fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<(), DisplayError> {
        if image.len() != (CURSOR_SIZE * CURSOR_SIZE) as usize
            || hot_x >= CURSOR_SIZE
            || hot_y >= CURSOR_SIZE
        {
            return Err(DisplayError::InvalidArgument);
        }
        let mut c = self.ctrl.lock();
        for (i, px) in image.iter().enumerate() {
            c.cursor_img.write::<u32>(i * 4, *px);
        }
        let full = Rect::new(0, 0, CURSOR_SIZE, CURSOR_SIZE);
        let cres = c.cursor_res;
        self.transfer_sync(&mut c, cres, full, 0)?;
        let res = c.cursor_res;
        drop(c);
        self.cursor_op(CursorOp::Update {
            res,
            hot: (hot_x, hot_y),
        })
    }

    fn hide_cursor(&self) -> Result<(), DisplayError> {
        self.cursor_op(CursorOp::Update {
            res: 0,
            hot: (0, 0),
        })
    }

    fn move_cursor(&self, x: u32, y: u32) -> Result<(), DisplayError> {
        // QEMU treats MOVE_CURSOR's resource id as "visible": pass the current state along.
        self.cursor_op(CursorOp::Move { x, y })
    }

    fn set_mode(&self, width: u32, height: u32) -> Result<ModeInfo, DisplayError> {
        let mut c = self.ctrl.lock();
        // In-flight presents reference the old resource, which is unreferenced below.
        let first = c.next;
        for k in 0..NBATCH {
            self.reclaim(&mut c, (first + k) % NBATCH);
        }
        let (fb, res) = self.create_scanout(&mut c, width, height)?;
        let old = c.fb_res;
        c.fb = fb.clone();
        c.fb_res = res;
        *self.fb.lock() = fb;
        let m = c.fb.mode();
        display::update_screen_size(m);
        let _ = self.unref(&mut c, old);
        info!("virtio-gpu: mode set to {}x{}", m.width, m.height);
        Ok(m)
    }

    fn preferred_mode(&self) -> Option<(u32, u32)> {
        if self.mode_event.swap(false, Ordering::AcqRel) {
            let mut c = self.ctrl.lock();
            if let Some((w, h)) = self.display_info(&mut c) {
                self.preferred
                    .store((w as u64) << 32 | h as u64, Ordering::Relaxed);
            }
        }
        let p = self.preferred.load(Ordering::Relaxed);
        let (w, h) = ((p >> 32) as u32, p as u32);
        let m = self.mode();
        (p != 0 && (w, h) != (m.width, m.height)).then_some((w, h))
    }

    fn set_observer(&self, obs: Option<Observer>) {
        self.observer.set(obs);
    }

    fn mode_event_pending(&self) -> bool {
        self.mode_event.load(Ordering::Acquire)
    }
}
