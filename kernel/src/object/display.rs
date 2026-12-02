//! The `Display` kernel object: userspace's handle on the primary display (see
//! `vibe_abi::display` for the frame protocol a compositor follows).
//!
//! * One instance for the kernel's lifetime ([`get`]), created when init starts; init receives
//!   the only handle with [`RIGHTS`] and hands duplicates on. `READ`: info and waiting;
//!   `MAP`: the framebuffer VMO (writable only with `WRITE`); `WRITE`: present and cursor;
//!   `MANAGE`: mode changes.
//! * Pacing: `PRESENT_DONE` is asserted while every present submitted through this object has
//!   completed. The decision "is everything done?" is taken under `pace` both when a present
//!   is submitted and in the device observer (IRQ context), so a completion can never slip
//!   between the check and the signal update.
//! * Cursor tracking: while enabled, the object owns an input subscription whose observer
//!   (called in the input interrupt) folds pointer events into a position and moves the
//!   hardware cursor on every `SYN_REPORT` — no thread, no userspace round trip.
//! * Controller: the last process that presented or touched the cursor. When it exits
//!   ([`process_exited`], called from process teardown) cursor tracking stops and the cursor is
//!   hidden, so the next owner starts from a clean state. Cursor changes and that reset are
//!   serialised (`owner_ctl`): a new controller enabling tracking while the old one's
//!   teardown runs never has its state reset by it.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use vibe_abi::{DisplayInfo, display as dabi, input as iabi, obj, rights, signals};

use super::vmo::{PageSource, Vmo};
use super::{Error, KResult, KernelObject, SignalState, new_koid};
use crate::arch::mmu::MapFlags;
use crate::drivers::display::{
    self, CURSOR_SIZE, DisplayDevice, DisplayError, Framebuffer, ModeInfo, PixelFormat, Rect,
};
use crate::drivers::input::{self, InputEvent, InputQueue};
use crate::drivers::observer::Observer;
use crate::info;
use crate::mm::{PAGE_SIZE, PhysAddr};
use crate::sync::{Mutex, Once, SpinLock};

/// Rights of the handle init receives.
pub const RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE | rights::MAP | rights::MANAGE;

/// Pacing hint reported to userspace (QEMU's UIs refresh at 60 Hz; there is no vblank).
pub const REFRESH_MHZ: u32 = 60_000;

/// Cursor position as the kernel sees it.
struct Tracker {
    x: i32,
    y: i32,
    /// Position being assembled from the current input packet.
    nx: i32,
    ny: i32,
    moved: bool,
}

pub struct Display {
    koid: u64,
    signals: SignalState,
    dev: &'static dyn DisplayDevice,
    /// Highest sequence number submitted through this object.
    pace: SpinLock<u64>,
    /// pid of the controller (0: none).
    controller: AtomicU64,
    cursor_visible: AtomicBool,
    mode_serial: AtomicU32,
    tracker: SpinLock<Tracker>,
    /// The input subscription feeding cursor tracking, while enabled.
    track_sub: SpinLock<Option<Arc<InputQueue>>>,
    /// Serialises enabling/disabling tracking (subscribing happens outside `track_sub`).
    track_ctl: Mutex<()>,
    /// Serialises cursor/tracking changes with the controller's exit reset (taken before
    /// `track_ctl`).
    owner_ctl: Mutex<()>,
    /// The device observer points at this object.
    observing: AtomicBool,
}

static DISPLAY: Once<Arc<Display>> = Once::new();

/// The display object, created on first use (`None` on a headless machine).
pub fn get() -> Option<Arc<Display>> {
    let dev = display::get()?;
    let d = DISPLAY.call_once(|| {
        let d = Display::new(dev);
        d.observe(true);
        d
    });
    Some(d.clone())
}

/// Process teardown hook: if `pid` controlled the display, stop cursor tracking and hide the
/// cursor (the last frame stays on screen).
pub fn process_exited(pid: u64) {
    let Some(d) = DISPLAY.get() else { return };
    if pid == 0 || d.controller.load(Ordering::Acquire) != pid {
        return;
    }
    let _owner = d.owner_ctl.lock();
    if d.controller
        .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let tracked = d.set_tracking(false);
    let visible = d.cursor_visible.swap(false, Ordering::AcqRel);
    if visible {
        let _ = d.dev.hide_cursor();
    }
    if tracked || visible {
        info!(
            "display: controller pid {} exited: cursor hidden, tracking off",
            pid
        );
    }
}

impl PageSource for Framebuffer {
    fn page(&self, idx: usize) -> PhysAddr {
        Framebuffer::page(self, idx)
    }
}

fn dev_err(e: DisplayError) -> Error {
    match e {
        DisplayError::InvalidArgument => Error::INVALID,
        DisplayError::NoMemory => Error::NO_MEMORY,
        DisplayError::Device => Error::IO,
        DisplayError::Unsupported => Error::UNSUPPORTED,
    }
}

fn device_observer(ctx: usize) {
    // SAFETY: `ctx` is the address of a `Display` that installed this observer and removes it
    // before it is dropped (`observe(false)` in `Drop`).
    let d = unsafe { &*(ctx as *const Display) };
    d.on_device();
}

fn track_observer(ctx: usize) {
    // SAFETY: as in `device_observer`: the subscription carrying this observer is removed from
    // the input registry (which serialises with every notification) before the `Display` dies.
    let d = unsafe { &*(ctx as *const Display) };
    d.drain_tracking();
}

impl Display {
    /// A display object over `dev`, not yet observing the device (see [`get`]).
    pub fn new(dev: &'static dyn DisplayDevice) -> Arc<Self> {
        let m = dev.mode();
        let presented = dev.presented_seq();
        let (cx, cy) = ((m.width / 2) as i32, (m.height / 2) as i32);
        Arc::new(Self {
            koid: new_koid(),
            signals: SignalState::new(signals::PRESENT_DONE),
            dev,
            pace: SpinLock::new(presented),
            controller: AtomicU64::new(0),
            cursor_visible: AtomicBool::new(false),
            mode_serial: AtomicU32::new(1),
            tracker: SpinLock::new(Tracker {
                x: cx,
                y: cy,
                nx: cx,
                ny: cy,
                moved: false,
            }),
            track_sub: SpinLock::new(None),
            track_ctl: Mutex::new(()),
            owner_ctl: Mutex::new(()),
            observing: AtomicBool::new(false),
        })
    }

    /// Installs (or removes) this object as the device's observer.
    pub fn observe(&self, on: bool) {
        let obs = on.then_some(Observer {
            func: device_observer,
            ctx: self as *const Self as usize,
        });
        self.dev.set_observer(obs);
        self.observing.store(on, Ordering::Release);
        if on {
            self.on_device();
        }
    }

    pub fn mode(&self) -> ModeInfo {
        self.dev.mode()
    }

    /// Records `pid` as the controller. Called *after* each state change, so a controller
    /// that dies mid-call (racing with another process's reset) still owns what it changed.
    fn claim(&self, pid: u64) {
        if pid != 0 {
            self.controller.store(pid, Ordering::Release);
        }
    }

    pub fn controller(&self) -> u64 {
        self.controller.load(Ordering::Acquire)
    }

    /// Device observer body (IRQ context or a presenting thread): present completion and mode
    /// events.
    fn on_device(&self) {
        {
            let submitted = self.pace.lock();
            if self.dev.presented_seq() >= *submitted {
                self.signals.update(0, signals::PRESENT_DONE);
            }
        }
        if self.dev.mode_event_pending() {
            self.signals.update(0, signals::MODE_CHANGED);
        }
    }

    /// `DISPLAY_INFO`. Clears `MODE_CHANGED` (before consuming the host's event, so a new one
    /// re-asserts it).
    pub fn info(&self) -> DisplayInfo {
        self.signals.update(signals::MODE_CHANGED, 0);
        let preferred = self.dev.preferred_mode().unwrap_or((0, 0));
        let fb = self.dev.framebuffer();
        let m = fb.mode();
        let (cx, cy) = {
            let t = self.tracker.lock();
            (t.x, t.y)
        };
        let mut flags = 0;
        if self.cursor_visible.load(Ordering::Acquire) {
            flags |= dabi::FLAG_CURSOR_VISIBLE;
        }
        if self.track_sub.lock().is_some() {
            flags |= dabi::FLAG_CURSOR_TRACKING;
        }
        if !self.dev.has_hw_cursor() {
            flags |= dabi::FLAG_NO_HW_CURSOR;
        }
        if self.dev.fixed_mode() {
            flags |= dabi::FLAG_FIXED_MODE;
        }
        if self.dev.direct_scanout() {
            flags |= dabi::FLAG_DIRECT_SCANOUT;
        }
        DisplayInfo {
            width: m.width,
            height: m.height,
            stride: m.stride,
            format: match m.format {
                PixelFormat::Xrgb8888 => dabi::FORMAT_XRGB8888,
                PixelFormat::Argb8888 => dabi::FORMAT_ARGB8888,
            },
            fb_size: (fb.page_count() * PAGE_SIZE) as u64,
            refresh_mhz: REFRESH_MHZ,
            flags,
            mode_serial: self.mode_serial.load(Ordering::Acquire),
            preferred_width: preferred.0,
            preferred_height: preferred.1,
            cursor_x: cx,
            cursor_y: cy,
            _reserved: 0,
            submitted_seq: *self.pace.lock(),
            presented_seq: self.dev.presented_seq(),
        }
    }

    /// A VMO over the current framebuffer pages (kept alive by the VMO). `cache`:
    /// `vibe_abi::display::CACHE_*`.
    pub fn framebuffer_vmo(&self, cache: u32) -> KResult<Arc<Vmo>> {
        let fb = self.dev.framebuffer();
        let flags = match cache {
            // Framebuffer memory outside RAM (a firmware one) is never mapped cacheable.
            dabi::CACHE_DEFAULT if fb.uncached() => MapFlags::UNCACHED,
            dabi::CACHE_DEFAULT => MapFlags::READ,
            dabi::CACHE_WRITE_COMBINE => MapFlags::UNCACHED,
            dabi::CACHE_DEVICE => MapFlags::DEVICE,
            _ => return Err(Error::INVALID),
        };
        let size = fb.page_count() * PAGE_SIZE;
        Ok(Vmo::new_source(fb, size, flags))
    }

    /// `DISPLAY_PRESENT` on behalf of `pid`.
    pub fn present(&self, rects: &[Rect], pid: u64) -> KResult<u64> {
        let seq = self.dev.present(rects).map_err(dev_err);
        self.claim(pid);
        let seq = seq?;
        let mut submitted = self.pace.lock();
        *submitted = (*submitted).max(seq);
        if self.dev.presented_seq() >= *submitted {
            self.signals.update(0, signals::PRESENT_DONE);
        } else {
            self.signals.update(signals::PRESENT_DONE, 0);
        }
        Ok(seq)
    }

    pub fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32, pid: u64) -> KResult<()> {
        if image.len() != (CURSOR_SIZE * CURSOR_SIZE) as usize
            || hot_x >= CURSOR_SIZE
            || hot_y >= CURSOR_SIZE
        {
            return Err(Error::INVALID);
        }
        if !self.dev.has_hw_cursor() {
            return Err(Error::UNSUPPORTED);
        }
        let _owner = self.owner_ctl.lock();
        // Position the cursor where the kernel believes it is before showing it.
        let (x, y) = {
            let t = self.tracker.lock();
            (t.x, t.y)
        };
        let _ = self.dev.move_cursor(x as u32, y as u32);
        let r = self.dev.set_cursor(image, hot_x, hot_y).map_err(dev_err);
        if r.is_ok() {
            self.cursor_visible.store(true, Ordering::Release);
        }
        self.claim(pid);
        r
    }

    pub fn hide_cursor(&self, pid: u64) -> KResult<()> {
        let _owner = self.owner_ctl.lock();
        self.cursor_visible.store(false, Ordering::Release);
        let r = self.dev.hide_cursor().map_err(dev_err);
        self.claim(pid);
        r
    }

    /// Moves the cursor hotspot to `(x, y)`, clamped to the screen.
    pub fn move_cursor(&self, x: i64, y: i64, pid: u64) -> KResult<()> {
        let m = self.dev.mode();
        let x = x.clamp(0, m.width as i64 - 1) as i32;
        let y = y.clamp(0, m.height as i64 - 1) as i32;
        let r = {
            let mut t = self.tracker.lock();
            (t.x, t.y, t.nx, t.ny, t.moved) = (x, y, x, y, false);
            self.dev.move_cursor(x as u32, y as u32).map_err(dev_err)
        };
        self.claim(pid);
        r
    }

    pub fn cursor_pos(&self) -> (i32, i32) {
        let t = self.tracker.lock();
        (t.x, t.y)
    }

    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible.load(Ordering::Acquire)
    }

    pub fn is_tracking(&self) -> bool {
        self.track_sub.lock().is_some()
    }

    /// `DISPLAY_TRACK_CURSOR` on behalf of `pid`; returns the previous state. Without a
    /// hardware cursor there is nothing to move: enabling fails with `UNSUPPORTED`.
    pub fn track(&self, on: bool, pid: u64) -> KResult<bool> {
        if on && !self.dev.has_hw_cursor() {
            return Err(Error::UNSUPPORTED);
        }
        let _owner = self.owner_ctl.lock();
        let was = self.set_tracking(on);
        self.claim(pid);
        Ok(was)
    }

    fn set_tracking(&self, on: bool) -> bool {
        let _ctl = self.track_ctl.lock();
        let was = self.track_sub.lock().is_some();
        if on && !was {
            let q = input::subscribe();
            q.set_observer(Some(Observer {
                func: track_observer,
                ctx: self as *const Self as usize,
            }));
            *self.track_sub.lock() = Some(q);
            // Events that arrived before the slot was filled are folded in now.
            self.drain_tracking();
        } else if !on && was {
            let q = self.track_sub.lock().take();
            if let Some(q) = q {
                // After this no notification for `q` is running or can start.
                input::unsubscribe(&q);
                q.set_observer(None);
            }
        }
        was
    }

    /// Tracking observer body (input IRQ context): folds queued pointer events into the cursor
    /// position.
    fn drain_tracking(&self) {
        let sub = self.track_sub.lock();
        let Some(q) = sub.as_ref() else { return };
        let mut evs = [InputEvent::default(); 32];
        loop {
            let n = q.try_read(&mut evs);
            if n == 0 {
                break;
            }
            self.track_events(&evs[..n]);
        }
    }

    /// Applies pointer events; moves the hardware cursor at the end of each packet.
    pub fn track_events(&self, evs: &[InputEvent]) {
        let Some((w, h)) = display::screen_size() else {
            return;
        };
        let (maxx, maxy) = (w as i32 - 1, h as i32 - 1);
        let mut t = self.tracker.lock();
        for e in evs {
            match (e.ev_type, e.code) {
                (iabi::EV_ABS, iabi::ABS_X) => {
                    t.nx = e.value.clamp(0, maxx);
                    t.moved = true;
                }
                (iabi::EV_ABS, iabi::ABS_Y) => {
                    t.ny = e.value.clamp(0, maxy);
                    t.moved = true;
                }
                (iabi::EV_REL, iabi::REL_X) => {
                    t.nx = t.nx.saturating_add(e.value).clamp(0, maxx);
                    t.moved = true;
                }
                (iabi::EV_REL, iabi::REL_Y) => {
                    t.ny = t.ny.saturating_add(e.value).clamp(0, maxy);
                    t.moved = true;
                }
                (iabi::EV_SYN, iabi::SYN_REPORT) if t.moved => {
                    t.moved = false;
                    (t.x, t.y) = (t.nx, t.ny);
                    let _ = self.dev.move_cursor(t.x as u32, t.y as u32);
                }
                _ => {}
            }
        }
    }

    /// `DISPLAY_SET_MODE`.
    pub fn set_mode(&self, width: u32, height: u32) -> KResult<ModeInfo> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(Error::INVALID);
        }
        if self.dev.fixed_mode() {
            return Err(Error::UNSUPPORTED);
        }
        let m = self.dev.set_mode(width, height).map_err(dev_err)?;
        self.mode_serial.fetch_add(1, Ordering::AcqRel);
        {
            let mut t = self.tracker.lock();
            t.x = t.x.min(m.width as i32 - 1);
            t.y = t.y.min(m.height as i32 - 1);
            (t.nx, t.ny) = (t.x, t.y);
        }
        self.signals.update(0, signals::MODE_CHANGED);
        self.on_device();
        Ok(m)
    }

    pub fn signal_state(&self) -> &SignalState {
        &self.signals
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.set_tracking(false);
        if self.observing.load(Ordering::Acquire) {
            self.dev.set_observer(None);
        }
    }
}

impl KernelObject for Display {
    fn obj_type(&self) -> u32 {
        obj::DISPLAY
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}
